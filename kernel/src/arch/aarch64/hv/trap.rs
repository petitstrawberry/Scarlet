use core::arch::asm;
use core::sync::atomic::{AtomicU32, Ordering};

use super::guest_vcpu::GuestVcpu;
use super::switch::{HCR_EL2_HOST, HCR_EL2_VM, current_host_hv_context};
use super::sysreg::GuestSystemRegs;
use super::vgic_mmio::Accessor;
use super::vm::Vm;
use crate::arch::Trapframe;
use crate::hypervisor::types::{MmioExtend, VmExit};

const ESR_EC_SHIFT: u64 = 26;
const ESR_EC_MASK: u64 = 0x3f;
const ESR_ISS_MASK: u64 = 0x1ff_ffff;
/// Which instruction an `ESR_EC_WFX` trap is for: WFI, WFE, WFIT or WFET.
const ESR_WFX_TI_MASK: u32 = 0b11;
const ESR_WFX_TI_WFI: u32 = 0b00;

const ESR_EC_UNKNOWN: u32 = 0x00;
const ESR_EC_WFX: u32 = 0x01;
const ESR_EC_SVE_SIMD_FP: u32 = 0x07;
const ESR_EC_PAUTH: u32 = 0x09;
const ESR_EC_LS64: u32 = 0x0a;
const ESR_EC_SYSREG128: u32 = 0x14;
const ESR_EC_SVE: u32 = 0x19;
const ESR_EC_SME: u32 = 0x1d;
const ESR_EC_MOPS: u32 = 0x27;
const ESR_EC_ILL: u32 = 0x0e;
const ESR_EC_HVC64: u32 = 0x16;
const ESR_EC_SMC64: u32 = 0x17;
const ESR_EC_SYS64: u32 = 0x18;
const ESR_EC_IABT_LOW: u32 = 0x20;
const ESR_EC_DABT_LOW: u32 = 0x24;
const ESR_EC_DABT_CURRENT: u32 = 0x25;
const ESR_EC_BREAKPT_LOW: u32 = 0x30;
const ESR_EC_BRK64: u32 = 0x3c;

/// The trapped instruction is 32 bits long.
const ESR_IL: u64 = 1 << 25;
/// A synchronous external abort, not on a table walk.
const ESR_FSC_EXTERNAL: u64 = 0x10;
const ESR_WNR: u32 = 1 << 6;
const ESR_S1PTW: u32 = 1 << 7;
const ESR_FSC_TYPE_MASK: u32 = 0x3c;
const ESR_FSC_PERMISSION: u32 = 0x0c;
/// The abort is from a cache maintenance instruction.
const ESR_CM: u32 = 1 << 8;
/// The target register of the load has 64 bits.
const ESR_SF: u32 = 1 << 15;
const ESR_SSE: u32 = 1 << 21;
const ESR_ISV: u32 = 1 << 24;
const ESR_SAS_SHIFT: u32 = 22;
const ESR_SRT_SHIFT: u32 = 16;
const ESR_SRT_MASK: u32 = 0x1f;
const ESR_SYS64_ISS_DIR_READ: u32 = 1;
const ESR_SYS64_ISS_RT_MASK: u32 = 0x1f;
const ESR_SYS64_ISS_RT_SHIFT: u32 = 5;

const SYS_CNTFRQ_EL0: u32 = (3 << 14) | (3 << 11) | (14 << 7);
const SYS_CNTP_CTL_EL0: u32 = (3 << 14) | (3 << 11) | (14 << 7) | (2 << 3) | 1;
const SYS_CNTP_CVAL_EL0: u32 = (3 << 14) | (3 << 11) | (14 << 7) | (2 << 3) | 2;
const SYS_CNTP_TVAL_EL0: u32 = (3 << 14) | (3 << 11) | (14 << 7) | (2 << 3);
const SYS_CNTPCT_EL0: u32 = (3 << 14) | (3 << 11) | (14 << 7) | 1;
const SYS_CNTV_CTL_EL0: u32 = (3 << 14) | (3 << 11) | (14 << 7) | (3 << 3) | 1;
const SYS_CNTV_CVAL_EL0: u32 = (3 << 14) | (3 << 11) | (14 << 7) | (3 << 3) | 2;
const SYS_CNTV_TVAL_EL0: u32 = (3 << 14) | (3 << 11) | (14 << 7) | (3 << 3) | 0;
const SYS_CNTVCT_EL0: u32 = (3 << 14) | (3 << 11) | (14 << 7) | (0 << 3) | 2;
const SYS_TCR2_EL1: u32 = (3 << 14) | (2 << 7) | 3;
const SYS_PIRE0_EL1: u32 = (3 << 14) | (10 << 7) | (2 << 3) | 2;
const SYS_PIR_EL1: u32 = (3 << 14) | (10 << 7) | (2 << 3) | 3;
const SYS_AIDR_EL1: u32 = (3 << 14) | (1 << 11) | 7;
const SYS_REVIDR_EL1: u32 = (3 << 14) | 6;
const SYS_ACTLR_EL1: u32 = (3 << 14) | (1 << 7) | 1;
const SYS_ICC_SGI1R_EL1: u32 = (3 << 14) | (12 << 7) | (11 << 3) | 5;
const SYS_ICC_ASGI1R_EL1: u32 = (3 << 14) | (12 << 7) | (11 << 3) | 6;
const SYS_ICC_SGI0R_EL1: u32 = (3 << 14) | (12 << 7) | (11 << 3) | 7;
const SYS_MDSCR_EL1: u32 = (2 << 14) | (2 << 3) | 2;
const SYS_OSLSR_EL1: u32 = (2 << 14) | (1 << 7) | (1 << 3) | 4;
/// The OS lock is implemented, and not locked.
const OSLSR_UNLOCKED: u64 = 1 << 3;
/// Cache maintenance by set and way.
const SYS_DC_ISW: u32 = (1 << 14) | (7 << 7) | (6 << 3) | 2;
const SYS_DC_CSW: u32 = (1 << 14) | (7 << 7) | (10 << 3) | 2;
const SYS_DC_CISW: u32 = (1 << 14) | (7 << 7) | (14 << 3) | 2;
const TIMER_CTL_ENABLE: u64 = 1 << 0;
const TIMER_CTL_IMASK: u64 = 1 << 1;
const TIMER_CTL_ISTATUS: u64 = 1 << 2;

static UNKNOWN_GUEST_TRAP_DEBUG_COUNT: AtomicU32 = AtomicU32::new(0);

pub fn set_sbi_timer_next_event(_next_event: u64) {}

/// The access a data abort is for, from the syndrome of a single load or store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MmioAccess {
    size: u8,
    reg: usize,
    write: bool,
    extend: MmioExtend,
}

impl MmioAccess {
    /// `None` if the instruction accesses more than one register.
    fn decode(iss: u32) -> Option<Self> {
        (iss & ESR_ISV != 0).then_some(Self {
            size: 1 << ((iss >> ESR_SAS_SHIFT) & 0x3),
            reg: ((iss >> ESR_SRT_SHIFT) & ESR_SRT_MASK) as usize,
            write: iss & ESR_WNR != 0,
            extend: match (iss & ESR_SSE != 0, iss & ESR_SF != 0) {
                (false, _) => MmioExtend::Zero,
                (true, true) => MmioExtend::Sign64,
                (true, false) => MmioExtend::Sign32,
            },
        })
    }

    /// What a store writes.
    fn data(&self, trapframe: &Trapframe) -> u64 {
        MmioExtend::Zero.apply(read_register(trapframe, self.reg), self.size)
    }

    /// Finish a load that read `data`.
    fn complete(&self, trapframe: &mut Trapframe, data: u64) {
        write_register(trapframe, self.reg, self.extend.apply(data, self.size));
    }
}

/// Register 31 is XZR in the instructions that trap, never SP.
fn read_register(trapframe: &Trapframe, reg: usize) -> u64 {
    trapframe.regs.reg.get(reg).map_or(0, |value| *value as u64)
}

fn write_register(trapframe: &mut Trapframe, reg: usize, value: u64) {
    if let Some(register) = trapframe.regs.reg.get_mut(reg) {
        *register = value as usize;
    }
}

fn esr_sys64_to_sysreg(iss: u32) -> u32 {
    let op0 = (iss >> 20) & 0x3;
    let op1 = (iss >> 14) & 0x7;
    let crn = (iss >> 10) & 0xf;
    let crm = (iss >> 1) & 0xf;
    let op2 = (iss >> 17) & 0x7;
    ((op0 as u32) << 14)
        | ((op1 as u32) << 11)
        | ((crn as u32) << 7)
        | ((crm as u32) << 3)
        | (op2 as u32)
}

fn read_cntpct_el0() -> u64 {
    let value: u64;
    // SAFETY: reading the architected physical counter is side-effect free.
    unsafe {
        asm!("mrs {0}, cntpct_el0", out(reg) value, options(nostack));
    }
    value
}

fn guest_virtual_count(sysregs: &GuestSystemRegs) -> u64 {
    read_cntpct_el0().wrapping_sub(sysregs.cntvoff_el2)
}

fn read_cntfrq_el0() -> u64 {
    let value: u64;
    // SAFETY: reading the architected counter frequency is side-effect free.
    unsafe {
        asm!("mrs {0}, cntfrq_el0", out(reg) value, options(nostack));
    }
    value
}

fn timer_ctl_with_status(sysregs: &GuestSystemRegs) -> u64 {
    let mut ctl = sysregs.cntv_ctl_el0;
    if (ctl & TIMER_CTL_ENABLE) != 0 && guest_virtual_count(sysregs) >= sysregs.cntv_cval_el0 {
        ctl |= TIMER_CTL_ISTATUS;
    } else {
        ctl &= !TIMER_CTL_ISTATUS;
    }
    ctl
}

fn emulate_timer_sysreg(
    trapframe: &mut Trapframe,
    guest: &mut GuestVcpu,
    sysreg: u32,
    reg: usize,
    is_read: bool,
) -> bool {
    let sysregs = &mut guest.sysregs;
    let source = read_register(trapframe, reg);

    match sysreg {
        SYS_CNTFRQ_EL0 if is_read => {
            write_register(trapframe, reg, read_cntfrq_el0());
        }
        SYS_CNTPCT_EL0 | SYS_CNTVCT_EL0 if is_read => {
            write_register(trapframe, reg, guest_virtual_count(sysregs));
        }
        SYS_CNTP_CTL_EL0 | SYS_CNTV_CTL_EL0 if is_read => {
            write_register(trapframe, reg, timer_ctl_with_status(sysregs));
        }
        SYS_CNTP_CTL_EL0 | SYS_CNTV_CTL_EL0 => {
            sysregs.cntv_ctl_el0 = source & (TIMER_CTL_ENABLE | TIMER_CTL_IMASK);
        }
        SYS_CNTP_CVAL_EL0 | SYS_CNTV_CVAL_EL0 if is_read => {
            write_register(trapframe, reg, sysregs.cntv_cval_el0);
        }
        SYS_CNTP_CVAL_EL0 | SYS_CNTV_CVAL_EL0 => {
            sysregs.cntv_cval_el0 = source;
        }
        SYS_CNTP_TVAL_EL0 | SYS_CNTV_TVAL_EL0 if is_read => {
            write_register(
                trapframe,
                reg,
                sysregs
                    .cntv_cval_el0
                    .wrapping_sub(guest_virtual_count(sysregs)) as u32 as u64,
            );
        }
        SYS_CNTP_TVAL_EL0 | SYS_CNTV_TVAL_EL0 => {
            // TVAL is signed 32-bit, including when the MSR source is 64-bit.
            sysregs.cntv_cval_el0 =
                guest_virtual_count(sysregs).wrapping_add(source as u32 as i32 as i64 as u64);
        }
        _ => return false,
    }

    trapframe.elr = trapframe.elr.wrapping_add(4);
    true
}

/// Registers with fixed content.
fn constant_sysreg(vm: &Vm, sysreg: u32) -> Option<u64> {
    match sysreg {
        SYS_REVIDR_EL1 | SYS_AIDR_EL1 | SYS_ACTLR_EL1 => Some(0),
        SYS_OSLSR_EL1 => Some(OSLSR_UNLOCKED),
        _ => super::id_regs::read(sysreg, vm.has_gic()),
    }
}

/// Whether to drop writes to a register. Breakpoints and watchpoints (op0 is 2)
/// also read as zero, as they belong to the host. Caches need no maintenance by
/// set and way: a guest does it to turn them off, which SHV does not follow.
fn is_ignored(sysreg: u32, is_read: bool) -> bool {
    const DEBUG: u32 = 2;
    const DEBUG_EL1: u32 = 0;
    const DEBUG_EL0: u32 = 3;
    let op1 = (sysreg >> 11) & 0x7;
    sysreg >> 14 == DEBUG && matches!(op1, DEBUG_EL1 | DEBUG_EL0)
        || !is_read
            && matches!(
                sysreg,
                SYS_ACTLR_EL1 | SYS_DC_ISW | SYS_DC_CSW | SYS_DC_CISW
            )
}

fn emulate_el1_sysreg(
    trapframe: &mut Trapframe,
    guest: &mut GuestVcpu,
    sysreg: u32,
    reg: usize,
    is_read: bool,
) -> bool {
    let sysregs = &mut guest.sysregs;
    let value = match sysreg {
        SYS_TCR2_EL1 => &mut sysregs.tcr2_el1,
        SYS_PIRE0_EL1 => &mut sysregs.pire0_el1,
        SYS_PIR_EL1 => &mut sysregs.pir_el1,
        SYS_MDSCR_EL1 => &mut sysregs.mdscr_el1,
        _ => return false,
    };

    if is_read {
        write_register(trapframe, reg, *value);
    } else {
        *value = read_register(trapframe, reg);
    }

    trapframe.elr = trapframe.elr.wrapping_add(4);
    true
}

/// Have the guest see the instruction it trapped on as undefined.
fn inject_undefined(trapframe: &mut Trapframe, guest: &mut GuestVcpu) {
    let esr = u64::from(ESR_EC_UNKNOWN) << ESR_EC_SHIFT | ESR_IL;
    guest.take_exception(trapframe, esr, None);
}

/// Have the guest see a failed access, for a load or store that touches a device
/// in a way SHV cannot tell the VMM.
fn inject_external_abort(trapframe: &mut Trapframe, guest: &mut GuestVcpu, address: u64) {
    const PSTATE_EL_MASK: u64 = 0b11 << 2;
    let ec = if trapframe.spsr & PSTATE_EL_MASK == 0 {
        ESR_EC_DABT_LOW
    } else {
        ESR_EC_DABT_CURRENT
    };
    let esr = u64::from(ec) << ESR_EC_SHIFT | ESR_IL | ESR_FSC_EXTERNAL;
    guest.take_exception(trapframe, esr, Some(address));
}

/// Emulate a trapped access to a system register, or a trapped instruction of
/// the same encoding space.
fn handle_sysreg_trap(
    trapframe: &mut Trapframe,
    vm: &Vm,
    gic_index: usize,
    guest: &mut GuestVcpu,
    iss: u32,
) {
    let sysreg = esr_sys64_to_sysreg(iss);
    let reg = ((iss >> ESR_SYS64_ISS_RT_SHIFT) & ESR_SYS64_ISS_RT_MASK) as usize;
    let is_read = (iss & ESR_SYS64_ISS_DIR_READ) != 0;

    if !is_read
        && matches!(
            sysreg,
            SYS_ICC_SGI1R_EL1 | SYS_ICC_ASGI1R_EL1 | SYS_ICC_SGI0R_EL1
        )
    {
        let value = read_register(trapframe, reg);
        let group1 = sysreg != SYS_ICC_SGI0R_EL1;
        vm.vgic().send_sgi(gic_index, value, group1);
        trapframe.elr = trapframe.elr.wrapping_add(4);
        return;
    }
    if emulate_el1_sysreg(trapframe, guest, sysreg, reg, is_read)
        || emulate_timer_sysreg(trapframe, guest, sysreg, reg, is_read)
    {
        return;
    }
    let constant = is_read.then(|| constant_sysreg(vm, sysreg)).flatten();
    if constant.is_none() && !is_ignored(sysreg, is_read) {
        if UNKNOWN_GUEST_TRAP_DEBUG_COUNT.fetch_add(1, Ordering::Relaxed) < 32 {
            crate::println!(
                "[AARCH64-HV] undefined register access: op0={} op1={} CRn={} CRm={} op2={} read={} elr={:#x}",
                sysreg >> 14,
                sysreg >> 11 & 0x7,
                sysreg >> 7 & 0xf,
                sysreg >> 3 & 0xf,
                sysreg & 0x7,
                is_read,
                trapframe.elr
            );
        }
        inject_undefined(trapframe, guest);
        return;
    }
    if is_read {
        write_register(trapframe, reg, constant.unwrap_or(0));
    }
    trapframe.elr = trapframe.elr.wrapping_add(4);
}

/// Handle a data abort. `None` if the guest can continue.
fn handle_data_abort(
    trapframe: &mut Trapframe,
    vm: &Vm,
    gic_index: usize,
    guest: &mut GuestVcpu,
    iss: u32,
) -> Option<VmExit> {
    // Without the address the guest has to fault again.
    let (ipa, address) = guest_fault_addresses()?;
    let gic = vm.gic_frame(ipa);
    let device = vm.find_mmio_device(ipa);
    if gic.is_none() && device.is_none() {
        if let Some(result) =
            handle_guest_stage2_fault(vm, ipa, is_write_abort(ESR_EC_DABT_LOW, iss))
        {
            return result.err();
        }
        if iss & ESR_S1PTW != 0 {
            // The table walk's access is not the instruction's.
            return Some(FAILED_ACCESS);
        }
    }

    if iss & ESR_CM != 0 {
        // There is nothing to maintain for a device or read-only memory.
        trapframe.elr = trapframe.elr.wrapping_add(4);
        return None;
    }
    let Some(access) = MmioAccess::decode(iss) else {
        inject_external_abort(trapframe, guest, address);
        return None;
    };
    let epc = trapframe.elr;
    trapframe.elr = epc.wrapping_add(4);
    let MmioAccess { size, reg, .. } = access;

    if let Some((frame, offset)) = gic {
        let accessor = Accessor::Guest(gic_index);
        if access.write {
            let data = access.data(trapframe);
            vm.vgic().write(accessor, frame, offset, size, data);
        } else {
            let data = vm.vgic().read(accessor, frame, offset, size);
            access.complete(trapframe, data);
        }
        return None;
    }
    if let Some(device) = device {
        let offset = ipa - device.addr_range().0;
        if access.write {
            device.write(offset, size, access.data(trapframe));
        } else {
            let data = device.read(offset, size);
            access.complete(trapframe, data);
        }
        return None;
    }

    Some(if access.write {
        VmExit::MmioWrite {
            epc,
            addr: ipa,
            size,
            reg,
            data: access.data(trapframe),
        }
    } else {
        VmExit::MmioRead {
            epc,
            addr: ipa,
            size,
            reg,
            extend: access.extend,
        }
    })
}

/// The guest physical and the guest virtual address of a stage-2 fault. `None`
/// if the guest has to repeat the access for the first.
fn guest_fault_addresses() -> Option<(u64, u64)> {
    let (hpfar, far) = if super::super::has_el2_monitor() {
        super::nvhe::fault_addresses()
    } else {
        super::sysreg::fault_addresses()?
    };
    Some((((hpfar & !0xf) << 8) | (far & 0xfff), far))
}

/// Whether a stage-2 abort is for a write. One on a stage-1 table walk is taken
/// for a read first, so that tables may be in read-only memory. If the walk
/// also updates an entry, it faults again on the permission.
fn is_write_abort(ec: u32, iss: u32) -> bool {
    if iss & ESR_S1PTW != 0 {
        iss & ESR_FSC_TYPE_MASK == ESR_FSC_PERMISSION
    } else {
        ec == ESR_EC_DABT_LOW && iss & ESR_WNR != 0
    }
}

/// Map the page of a stage-2 abort. `None` if the VMM has to handle the access:
/// the address is in no slot, or it is a write to a read-only one.
fn handle_guest_stage2_fault(vm: &Vm, ipa: u64, write: bool) -> Option<Result<(), VmExit>> {
    let (slot, generation) = vm.memory_slot_for_mapping(ipa)?;
    if write && slot.flags.readonly {
        return None;
    }
    let page = match vm.resolve_slot_page(&slot, ipa, write, generation) {
        Ok(page) => page,
        Err(exit) => return Some(Err(exit)),
    };
    Some(
        vm.map_stage2_page(ipa, page, generation)
            .map_err(|_| FAILED_ACCESS),
    )
}

/// The exit for an access that neither memory nor the VMM can complete.
const FAILED_ACCESS: VmExit = VmExit::FailEntry {
    hardware_entry_failure_reason: 0,
};

fn handle_host_irq_from_guest(
    trap_kind: usize,
    _trapframe: &Trapframe,
    _guest: &GuestVcpu,
) -> bool {
    let cpu_id = crate::arch::get_cpu().get_cpuid() as u32;
    let mut must_exit_guest = false;

    if trap_kind == 2 && crate::arch::interrupt::is_arch_timer_pending() {
        crate::timer::handle_local_timer_irq();
        must_exit_guest |= crate::sched::scheduler::consume_guest_timer_reschedule(cpu_id as usize);
    }

    match crate::interrupt::InterruptManager::global()
        .claim_and_handle_pending_external_interrupt(cpu_id)
    {
        Ok(Some(pending)) => {
            let interrupt_id = pending.mapping.virq;
            if crate::arch::interrupt::is_reschedule_interrupt(&pending) {
                crate::sched::scheduler::acknowledge_reschedule_ipi(cpu_id as usize);
                crate::sched::scheduler::debug_log_reschedule_ipi(cpu_id as usize, false, false);
                crate::sched::scheduler::defer_reschedule(cpu_id as usize);
                must_exit_guest = true;
            } else {
                if interrupt_id == crate::drivers::pic::arm_generic_timer::timer_ppi_irq() {
                    crate::timer::handle_local_timer_irq();
                }
                // A device may have woken a thread that waits for this CPU.
                must_exit_guest |=
                    crate::sched::scheduler::consume_guest_timer_reschedule(cpu_id as usize);
            }
        }
        Ok(None) => {
            if crate::arch::interrupt::is_arch_timer_pending() {
                crate::timer::handle_local_timer_irq();
                must_exit_guest |=
                    crate::sched::scheduler::consume_guest_timer_reschedule(cpu_id as usize);
            }
        }
        Err(e) => {
            crate::println!("[AARCH64-HV] failed to handle host irq from guest: {}", e);
        }
    }

    must_exit_guest
}

pub fn is_from_guest() -> bool {
    if !super::super::is_vhe_enabled() {
        return false;
    }

    let hcr: u64;
    // SAFETY: reading HCR_EL2 is side-effect free at EL2.
    unsafe {
        asm!("mrs {0}, hcr_el2", out(reg) hcr, options(nostack));
    }
    (hcr & HCR_EL2_VM) != 0
}

pub fn arch_guest_trap_handler(
    trapframe: &mut Trapframe,
    vm: &Vm,
    gic_index: usize,
    guest: &mut GuestVcpu,
) -> Option<VmExit> {
    guest.sysregs.take_pending_into();

    let esr = trapframe.esr_el1;
    if esr == 1 || esr == 2 {
        return if handle_host_irq_from_guest(esr as usize, trapframe, guest) {
            Some(VmExit::HostInterrupt)
        } else {
            None
        };
    }

    let ec = ((esr >> ESR_EC_SHIFT) & ESR_EC_MASK) as u32;
    let iss = (esr & ESR_ISS_MASK) as u32;

    match ec {
        ESR_EC_WFX => {
            trapframe.elr = trapframe.elr.wrapping_add(4);
            if iss & ESR_WFX_TI_MASK == ESR_WFX_TI_WFI {
                Some(VmExit::Wfi)
            } else {
                // WFE also wakes for events SHV does not see, such as another
                // vCPU releasing a lock, and the timed forms for a timeout.
                // All may return early, so only give way to the host.
                Some(VmExit::HostInterrupt)
            }
        }
        ESR_EC_HVC64 | ESR_EC_SMC64 => {
            // HVC's preferred return address is already the next instruction.
            // An SMC trapped by HCR_EL2.TSC instead points at the SMC itself.
            let epc = if ec == ESR_EC_HVC64 {
                trapframe.elr.wrapping_sub(4)
            } else {
                let epc = trapframe.elr;
                trapframe.elr = trapframe.elr.wrapping_add(4);
                epc
            };
            Some(VmExit::FirmwareCall { epc })
        }
        ESR_EC_SYS64 => {
            handle_sysreg_trap(trapframe, vm, gic_index, guest, iss);
            None
        }
        // What the ID registers do not offer to the guest.
        ESR_EC_SVE_SIMD_FP | ESR_EC_PAUTH | ESR_EC_LS64 | ESR_EC_SYSREG128 | ESR_EC_SVE
        | ESR_EC_SME | ESR_EC_MOPS => {
            inject_undefined(trapframe, guest);
            None
        }
        ESR_EC_IABT_LOW => {
            let write = is_write_abort(ec, iss);
            let (ipa, _) = guest_fault_addresses()?;
            match handle_guest_stage2_fault(vm, ipa, write) {
                Some(result) => result.err(),
                // There is no instruction that the VMM could provide.
                None => Some(FAILED_ACCESS),
            }
        }
        ESR_EC_DABT_LOW => handle_data_abort(trapframe, vm, gic_index, guest, iss),
        ESR_EC_ILL => Some(VmExit::IllegalInstruction {
            epc: trapframe.elr,
            inst: None,
            inst_len: None,
        }),
        ESR_EC_BREAKPT_LOW | ESR_EC_BRK64 => Some(VmExit::Breakpoint { epc: trapframe.elr }),
        _ => {
            let count = UNKNOWN_GUEST_TRAP_DEBUG_COUNT.fetch_add(1, Ordering::Relaxed);
            if count < 32 {
                crate::println!(
                    "[AARCH64-HV] unknown trap esr={:#x} ec={:#x} iss={:#x} elr={:#x} spsr={:#x} addresses={:x?}",
                    esr,
                    ec,
                    iss,
                    trapframe.elr,
                    trapframe.spsr,
                    guest_fault_addresses()
                );
            }
            Some(VmExit::Unknown(esr))
        }
    }
}

pub fn clear_guest_mode() {
    if super::super::has_el2_monitor() {
        super::nvhe::retire_guest();
        return;
    }

    let host_hcr = current_host_hv_context().hcr_el2;
    let restore_hcr = if host_hcr == 0 {
        HCR_EL2_HOST
    } else {
        host_hcr
    };

    // SAFETY: restoring the host HCR_EL2 state and clearing VTTBR_EL2 is valid at EL2.
    unsafe {
        asm!(
            "msr hcr_el2, {restore_hcr}",
            "msr vttbr_el2, xzr",
            "isb",
            restore_hcr = in(reg) restore_hcr,
            options(nostack),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn mmio_accesses_are_decoded_from_the_syndrome() {
        // ldrsb x3, ldrsh w4 and strb wzr.
        let decode = MmioAccess::decode;
        let load = |size, reg, extend| MmioAccess {
            size,
            reg,
            write: false,
            extend,
        };
        let access = decode(ESR_ISV | ESR_SSE | ESR_SF | 3 << 16);
        assert_eq!(access, Some(load(1, 3, MmioExtend::Sign64)));
        let access = decode(ESR_ISV | ESR_SSE | 1 << 22 | 4 << 16);
        assert_eq!(access, Some(load(2, 4, MmioExtend::Sign32)));
        let access = decode(ESR_ISV | ESR_WNR | 31 << 16).unwrap();
        assert!(access.write);
        assert_eq!(access.data(&Trapframe::new()), 0);
        // ldp, for one, does not tell its registers.
        assert_eq!(decode(ESR_SSE), None);
    }

    #[test_case]
    fn loads_extend_into_the_whole_register() {
        let mut trapframe = Trapframe::new();
        trapframe.regs.reg[3] = usize::MAX;
        let mut access = MmioAccess::decode(ESR_ISV | 3 << 16).unwrap();
        access.complete(&mut trapframe, 0x1280);
        assert_eq!(trapframe.regs.reg[3], 0x80);
        access.reg = 31;
        access.complete(&mut trapframe, 1);
    }

    #[test_case]
    fn debug_registers_and_set_way_maintenance_are_ignored() {
        // DBGBVR0_EL1, TRCOSLAR (op1 is 1), DC CISW and DC ZVA.
        assert!(is_ignored((2 << 14) | 4, true));
        assert!(!is_ignored((2 << 14) | (1 << 11) | (1 << 7) | 4, true));
        assert!(is_ignored(SYS_DC_CISW, false));
        assert!(!is_ignored(
            (1 << 14) | (3 << 11) | (7 << 7) | (4 << 3) | 1,
            false
        ));
    }
}
