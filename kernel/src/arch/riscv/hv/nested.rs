//! The hypervisor extension as a guest sees it, for guests that are hypervisors.
//!
//! The hart runs both such a guest and the guest's own guests with V=1, so it
//! has only one set of VS-mode CSRs for them. [`Nested`] keeps the set that is
//! not in use, and the CSRs that the guest's HS-mode would have. The guest's
//! accesses to them raise a virtual-instruction exception and are emulated
//! here; the state they describe decides what the hart does at the next entry.

use super::csr::{self, GuestCsrState};
use super::guest_vcpu::GuestVcpu;
use super::mmu::TranslationOwner;
use super::shadow::{Access, NestedPage};
use super::trap::{self, INST_WFI};
use super::vm::Riscv64VmObject;
use super::{HEDELEG, HIDELEG, HSTATUS_VTW, nacl};
use crate::arch::{Mode, Trapframe};
use crate::hypervisor::types::VmExit;

pub(super) mod number {
    pub const VSSTATUS: u32 = 0x200;
    pub const VSIE: u32 = 0x204;
    pub const VSTVEC: u32 = 0x205;
    pub const VSSCRATCH: u32 = 0x240;
    pub const VSEPC: u32 = 0x241;
    pub const VSCAUSE: u32 = 0x242;
    pub const VSTVAL: u32 = 0x243;
    pub const VSIP: u32 = 0x244;
    pub const VSATP: u32 = 0x280;
    pub const HSTATUS: u32 = 0x600;
    pub const HEDELEG: u32 = 0x602;
    pub const HIDELEG: u32 = 0x603;
    pub const HIE: u32 = 0x604;
    pub const HTIMEDELTA: u32 = 0x605;
    pub const HCOUNTEREN: u32 = 0x606;
    pub const HGEIE: u32 = 0x607;
    pub const HENVCFG: u32 = 0x60a;
    pub const HTVAL: u32 = 0x643;
    pub const HIP: u32 = 0x644;
    pub const HVIP: u32 = 0x645;
    pub const HTINST: u32 = 0x64a;
    pub const HGATP: u32 = 0x680;
    pub const HGEIP: u32 = 0xe12;

    /// All of them. One that others depend on comes first.
    pub const ALL: [u32; 23] = [
        HSTATUS, HEDELEG, HIDELEG, HIE, HTIMEDELTA, HCOUNTEREN, HGEIE, HENVCFG, HVIP, HIP, HTVAL,
        HTINST, HGATP, VSSTATUS, VSIE, VSTVEC, VSSCRATCH, VSEPC, VSCAUSE, VSTVAL, VSIP, VSATP,
        HGEIP,
    ];
}

const HSTATUS_GVA: u64 = 1 << 6;
const HSTATUS_SPV: u64 = 1 << 7;
const HSTATUS_SPVP: u64 = 1 << 8;
const HSTATUS_HU: u64 = 1 << 9;
const HSTATUS_VTVM: u64 = 1 << 20;
const HSTATUS_VTSR: u64 = 1 << 22;
/// There are no guest external interrupts, so VGEIN is zero.
const HSTATUS_WRITABLE: u64 = HSTATUS_GVA
    | HSTATUS_SPV
    | HSTATUS_SPVP
    | HSTATUS_HU
    | HSTATUS_VTVM
    | HSTATUS_VTW
    | HSTATUS_VTSR;
/// VSXL: XLEN is 64 in VS-mode.
const HSTATUS_CONSTANT: u64 = 2 << 32;

const SSTATUS_SIE: u64 = 1 << 1;
const SSTATUS_SPIE: u64 = 1 << 5;
const SSTATUS_SPP: u64 = 1 << 8;
const SSTATUS_VS: u64 = 3 << 9;
const SSTATUS_FS: u64 = 3 << 13;
const SSTATUS_SUM: u64 = 1 << 18;
const SSTATUS_MXR: u64 = 1 << 19;
const SSTATUS_WRITABLE: u64 =
    SSTATUS_SIE | SSTATUS_SPIE | SSTATUS_SPP | SSTATUS_VS | SSTATUS_FS | SSTATUS_SUM | SSTATUS_MXR;
/// UXL: XLEN is 64 in VU-mode.
const SSTATUS_CONSTANT: u64 = 2 << 32;
const SSTATUS_SD: u64 = 1 << 63;

/// The exceptions that can happen in VS-mode or VU-mode and that a guest page
/// table does not decide. An ecall from VS-mode is not among them.
const HEDELEG_WRITABLE: u64 = 0xb1ff;
/// The bits of `hvip`, and of the other CSRs for VS-level interrupts.
const VS_INTERRUPTS: u64 = HIDELEG;
const VSSIP: u64 = 1 << 2;
/// Only the time, as for the guest itself.
const HCOUNTEREN_WRITABLE: u64 = 0x2;
const HGATP_WRITABLE: u64 = !(3 << 58 | 3);
pub(super) const HGATP_VMID_SHIFT: u32 = 44;
pub(super) const VMID_MASK: u64 = 0x3fff;

const INTERRUPT: u64 = 1 << 63;
const CAUSE_ECALL_FROM_VS: u64 = 10;
const CAUSE_FETCH_GUEST_PAGE_FAULT: u64 = 20;
const CAUSE_LOAD_GUEST_PAGE_FAULT: u64 = 21;
const CAUSE_VIRTUAL_INSTRUCTION: u64 = 22;
const CAUSE_STORE_GUEST_PAGE_FAULT: u64 = 23;

const INST_SRET: u32 = 0x1020_0073;

#[derive(Debug, Clone)]
pub struct Nested {
    /// Whether the guest has the hypervisor extension.
    pub(super) enabled: bool,
    /// Whether a guest of the guest runs, which `GuestVcpu`'s CSRs then belong to.
    pub(super) virt: bool,
    /// The CSRs of the one that does not run: the guest, or its guest.
    other: GuestCsrState,
    hstatus: u64,
    hedeleg: u64,
    hideleg: u64,
    /// VS-level bits only. While a guest runs, it has the delegated ones in `sie`.
    hie: u64,
    hvip: u64,
    hcounteren: u64,
    htimedelta: u64,
    htval: u64,
    htinst: u64,
    hgatp: u64,
    /// The guest was told of a software interrupt while its interrupts are held
    /// back, and has to be able to clear it.
    software_interrupt_taken: bool,
    /// Where the guest shares memory with us for the SBI's NACL extension.
    pub(super) shared_memory: Option<u64>,
}

/// What the hart's HS-mode CSRs hold while a guest runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HartConfig {
    hstatus: u64,
    hedeleg: u64,
    hideleg: u64,
    hcounteren: u64,
    htimedelta: u64,
}

impl HartConfig {
    /// For a guest that is no hypervisor, or not about to enter its guest.
    pub(super) const fn plain(htimedelta: u64) -> Self {
        Self {
            hstatus: HSTATUS_VTW,
            hedeleg: HEDELEG,
            hideleg: HIDELEG,
            hcounteren: HCOUNTEREN_WRITABLE,
            htimedelta,
        }
    }

    /// Load what differs from `current`, which the hart holds.
    pub(super) fn load(self, current: Option<Self>) {
        let differs = |field: fn(&Self) -> u64| {
            current
                .as_ref()
                .is_none_or(|current| field(current) != field(&self))
        };
        if differs(|config| config.hstatus) {
            let others = !(HSTATUS_VTW | HSTATUS_VTSR | HSTATUS_VTVM);
            csr::write_hstatus(csr::read_hstatus() & others | self.hstatus);
        }
        if differs(|config| config.hedeleg) {
            csr::write_hedeleg(self.hedeleg);
        }
        if differs(|config| config.hideleg) {
            csr::write_hideleg(self.hideleg);
        }
        if differs(|config| config.hcounteren) {
            csr::write_hcounteren(self.hcounteren);
        }
        if differs(|config| config.htimedelta) {
            csr::write_htimedelta(self.htimedelta);
        }
    }
}

/// A trap that the guest's HS-mode takes.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Trap {
    pub cause: u64,
    pub value: u64,
    /// For `htval`.
    pub guest_address: u64,
    /// For `htinst`.
    pub instruction: u64,
    /// Whether `value` is an address of the guest's guest.
    pub is_guest_virtual: bool,
}

impl Nested {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            virt: false,
            other: GuestCsrState::default(),
            hstatus: 0,
            hedeleg: 0,
            hideleg: 0,
            hie: 0,
            hvip: 0,
            hcounteren: 0,
            htimedelta: 0,
            htval: 0,
            htinst: 0,
            hgatp: 0,
            software_interrupt_taken: false,
            shared_memory: None,
        }
    }

    /// The page table of the guest's guest, if that runs.
    pub(super) fn active_hgatp(&self) -> Option<u64> {
        self.virt.then_some(self.hgatp)
    }

    /// Whether an SRET of the guest would enter its guest.
    ///
    /// A trap that the guest takes in this state clears `hstatus.SPV`, so we have
    /// to see all of them. They are not delegated then, and interrupts are held
    /// back to be delivered by [`deliver_interrupt`].
    fn is_entry_prepared(&self) -> bool {
        self.enabled && !self.virt && self.hstatus & HSTATUS_SPV != 0
    }

    pub(super) fn hart_config(&self, time_delta: u64) -> HartConfig {
        let plain = HartConfig::plain(time_delta);
        if self.virt {
            HartConfig {
                hstatus: HSTATUS_VTW | self.hstatus & (HSTATUS_VTSR | HSTATUS_VTVM),
                hedeleg: HEDELEG & self.hedeleg,
                hideleg: HIDELEG & self.hideleg,
                hcounteren: HCOUNTEREN_WRITABLE & self.hcounteren,
                htimedelta: time_delta.wrapping_add(self.htimedelta),
            }
        } else if self.is_entry_prepared() {
            HartConfig {
                hstatus: HSTATUS_VTW | HSTATUS_VTSR,
                hedeleg: 0,
                ..plain
            }
        } else {
            plain
        }
    }

    /// The `hvip` for the hart, given the guest's pending interrupts.
    pub(super) fn hvip_for_entry(&self, pending: u64) -> u64 {
        if self.virt {
            self.hvip & self.hideleg
        } else if !self.is_entry_prepared() {
            pending
        } else if self.software_interrupt_taken {
            pending & VSSIP
        } else {
            0
        }
    }

    /// Take over what the guest's guest did to the hart's `hvip`. It can write
    /// only VSSIP, through `sip`.
    pub(super) fn save_guest_hvip(&mut self, left: u64) {
        let writable = self.hideleg & VSSIP;
        self.hvip = self.hvip & !writable | left & writable;
    }

    /// Notice whether the guest has cleared its software interrupt.
    pub(super) fn save_own_hvip(&mut self, left: u64) {
        self.software_interrupt_taken &= left & VSSIP != 0;
    }

    /// The guest's guest interrupts that are pending and enabled, by who gets
    /// them: the guest, or its guest. `sie` is that of the guest's guest.
    fn guest_interrupts(&self, sie: u64) -> (u64, u64) {
        let pending = self.hvip & VS_INTERRUPTS;
        (
            pending & !self.hideleg & self.hie,
            pending & self.hideleg & sie << 1,
        )
    }

    /// The units in `sstatus` that the guest has off, which its guest can then
    /// not use either.
    pub(super) fn disabled_units(&self) -> u64 {
        if !self.virt {
            return 0;
        }
        [SSTATUS_FS, SSTATUS_VS]
            .into_iter()
            .filter(|unit| self.other.sstatus & unit == 0)
            .sum()
    }

    /// Set `hstatus`, as an instruction or as shared memory asks for.
    fn write_hstatus(&mut self, value: u64) {
        self.hstatus = value & HSTATUS_WRITABLE;
    }

    /// Exchange `hstatus` for `value`.
    pub(super) fn swap_hstatus(&mut self, value: u64) -> u64 {
        let old = self.hstatus | HSTATUS_CONSTANT;
        self.write_hstatus(value);
        old
    }
}

/// The value that `sstatus` reads as after a write of `value`.
fn legalize_sstatus(value: u64) -> u64 {
    let value = value & SSTATUS_WRITABLE | SSTATUS_CONSTANT;
    let is_dirty = value & SSTATUS_FS == SSTATUS_FS || value & SSTATUS_VS == SSTATUS_VS;
    value | if is_dirty { SSTATUS_SD } else { 0 }
}

impl GuestVcpu {
    /// The CSRs of the guest itself, not of its guest.
    fn own_csrs(&self) -> &GuestCsrState {
        if self.nested.virt {
            &self.nested.other
        } else {
            &self.csrs
        }
    }

    /// The VS-mode CSRs as the guest's HS-mode sees them. It must be running.
    fn vs_csrs(&mut self) -> &mut GuestCsrState {
        debug_assert!(!self.nested.virt);
        &mut self.nested.other
    }

    /// Change between the guest and its guest.
    fn switch_world(&mut self) {
        let nested = &mut self.nested;
        core::mem::swap(&mut self.csrs, &mut nested.other);
        nested.virt = !nested.virt;
        if nested.virt {
            self.csrs.sie = (nested.hie & nested.hideleg) >> 1;
            // The hart marks a unit as dirty in both of its registers. We see just
            // that of the guest's guest, which it can clean before it is left, so
            // the guest has to expect that everything was used.
            for unit in [SSTATUS_FS, SSTATUS_VS] {
                if nested.other.sstatus & unit != 0 {
                    nested.other.sstatus |= unit;
                }
            }
        } else {
            let sie = nested.other.sie << 1 & nested.hideleg;
            nested.hie = nested.hie & !nested.hideleg | sie;
        }
    }

    /// Enter the trap handler in the CSRs in use. Returns its address.
    pub(super) fn enter_handler(&mut self, pc: u64, cause: u64, value: u64) -> u64 {
        let old = self.csrs.sstatus;
        let mut sstatus = old & !(SSTATUS_SIE | SSTATUS_SPIE | SSTATUS_SPP);
        if old & SSTATUS_SIE != 0 {
            sstatus |= SSTATUS_SPIE;
        }
        if self.mode == Mode::GuestKernel {
            sstatus |= SSTATUS_SPP;
        }
        self.csrs.sstatus = sstatus;
        self.csrs.sepc = pc;
        self.csrs.scause = cause;
        self.csrs.stval = value;
        self.mode = Mode::GuestKernel;
        let base = self.csrs.stvec & !0x3;
        let is_vectored = self.csrs.stvec & 0x3 == 1;
        // Only interrupts are vectored.
        if cause & INTERRUPT != 0 && is_vectored {
            base.wrapping_add((cause & !INTERRUPT) * 4)
        } else {
            base
        }
    }

    /// Have the guest's HS-mode take a trap at `pc`, of itself or its guest.
    /// Returns the address of its handler.
    pub(super) fn trap_to_supervisor(&mut self, pc: u64, trap: Trap) -> u64 {
        let nested = &mut self.nested;
        let was_virt = nested.virt;
        nested.hstatus &= !(HSTATUS_SPV | HSTATUS_GVA);
        if was_virt {
            nested.hstatus &= !HSTATUS_SPVP;
            nested.hstatus |= HSTATUS_SPV;
            if self.mode == Mode::GuestKernel {
                nested.hstatus |= HSTATUS_SPVP;
            }
        }
        if trap.is_guest_virtual {
            nested.hstatus |= HSTATUS_GVA;
        }
        nested.htval = trap.guest_address;
        nested.htinst = trap.instruction;
        const SOFTWARE: u64 = INTERRUPT | 1;
        nested.software_interrupt_taken = trap.cause == SOFTWARE;
        if was_virt {
            self.switch_world();
        }
        self.enter_handler(pc, trap.cause, trap.value)
    }

    /// Execute the guest's SRET. Returns where it continues.
    pub(super) fn return_from_supervisor(&mut self) -> u64 {
        let pc = self.csrs.sepc & !0x1;
        let old = self.csrs.sstatus;
        self.mode = if old & SSTATUS_SPP != 0 {
            Mode::GuestKernel
        } else {
            Mode::GuestUser
        };
        let mut sstatus = old & !(SSTATUS_SIE | SSTATUS_SPP) | SSTATUS_SPIE;
        if old & SSTATUS_SPIE != 0 {
            sstatus |= SSTATUS_SIE;
        }
        self.csrs.sstatus = sstatus;
        self.nested.software_interrupt_taken = false;
        if self.nested.hstatus & HSTATUS_SPV != 0 {
            self.nested.hstatus &= !HSTATUS_SPV;
            self.switch_world();
        }
        pc
    }

    /// The interrupt that the guest's HS-mode takes now but the hart does not
    /// deliver by itself. `sip` has the guest's own interrupts.
    fn undelivered_interrupt(&self, sip: u64) -> Option<u64> {
        let nested = &self.nested;
        if !nested.enabled {
            return None;
        }
        let own = self.own_csrs();
        let is_masked =
            !nested.virt && self.mode == Mode::GuestKernel && own.sstatus & SSTATUS_SIE == 0;
        if is_masked {
            return None;
        }
        let mut pending = nested.guest_interrupts(0).0;
        if nested.virt || nested.is_entry_prepared() {
            pending |= sip & own.sie;
        }
        // From the highest priority to the lowest.
        [9, 1, 5, 10, 2, 6]
            .into_iter()
            .find(|cause| pending & 1 << cause != 0)
    }

    /// Whether an interrupt is pending that completes a WFI. `sip` as above.
    pub(super) fn is_woken_by(&self, sip: u64) -> bool {
        let nested = &self.nested;
        if sip & self.own_csrs().sie != 0 {
            return true;
        }
        let (own, delegated) = nested.guest_interrupts(self.csrs.sie);
        own != 0 || nested.virt && delegated != 0
    }

    /// Read a CSR of the hypervisor extension. `None` if there is no such CSR.
    pub(super) fn read_hypervisor_csr(&mut self, csr: u32) -> Option<u64> {
        let nested = &self.nested;
        let (hideleg, hie, hvip) = (nested.hideleg, nested.hie, nested.hvip);
        Some(match csr {
            number::VSSTATUS => legalize_sstatus(self.vs_csrs().sstatus),
            number::VSIE => (hie & hideleg) >> 1,
            number::VSTVEC => self.vs_csrs().stvec,
            number::VSSCRATCH => self.vs_csrs().sscratch,
            number::VSEPC => self.vs_csrs().sepc,
            number::VSCAUSE => self.vs_csrs().scause,
            number::VSTVAL => self.vs_csrs().stval,
            number::VSIP => (hvip & hideleg) >> 1,
            number::VSATP => self.vs_csrs().satp,
            number::HSTATUS => nested.hstatus | HSTATUS_CONSTANT,
            number::HEDELEG => nested.hedeleg,
            number::HIDELEG => hideleg,
            number::HIE => hie,
            number::HTIMEDELTA => nested.htimedelta,
            number::HCOUNTEREN => nested.hcounteren,
            number::HTVAL => nested.htval,
            number::HIP | number::HVIP => hvip,
            number::HTINST => nested.htinst,
            number::HGATP => nested.hgatp,
            // Neither guest external interrupts nor what henvcfg enables exist.
            number::HGEIE | number::HGEIP | number::HENVCFG => 0,
            _ => return None,
        })
    }

    /// Write a CSR that `read_hypervisor_csr` knows. Bits that it does not
    /// implement stay as they are.
    pub(super) fn write_hypervisor_csr(&mut self, csr: u32, value: u64) {
        let nested = &mut self.nested;
        let hideleg = nested.hideleg;
        let merge = |old: u64, new: u64, writable: u64| old & !writable | new & writable;
        match csr {
            number::VSSTATUS => self.vs_csrs().sstatus = legalize_sstatus(value),
            number::VSIE => nested.hie = merge(nested.hie, value << 1, hideleg),
            number::VSTVEC => self.vs_csrs().stvec = value & !0x2,
            number::VSSCRATCH => self.vs_csrs().sscratch = value,
            number::VSEPC => self.vs_csrs().sepc = value & !0x1,
            number::VSCAUSE => self.vs_csrs().scause = value,
            number::VSTVAL => self.vs_csrs().stval = value,
            number::VSIP => nested.hvip = merge(nested.hvip, value << 1, hideleg & VSSIP),
            number::VSATP if csr::has_satp_mode(value >> 60) => self.vs_csrs().satp = value,
            number::HSTATUS => nested.write_hstatus(value),
            number::HEDELEG => nested.hedeleg = value & HEDELEG_WRITABLE,
            number::HIDELEG => nested.hideleg = value & VS_INTERRUPTS,
            number::HIE => nested.hie = value & VS_INTERRUPTS,
            number::HTIMEDELTA => nested.htimedelta = value,
            number::HCOUNTEREN => nested.hcounteren = value & HCOUNTEREN_WRITABLE,
            number::HTVAL => nested.htval = value,
            number::HIP => nested.hvip = merge(nested.hvip, value, VSSIP),
            number::HVIP => nested.hvip = value & VS_INTERRUPTS,
            number::HTINST => nested.htinst = value,
            number::HGATP if super::shadow::has_mode(value) => {
                nested.hgatp = value & HGATP_WRITABLE;
            }
            _ => {}
        }
    }

    /// Execute a CSR instruction on a CSR of the hypervisor extension. `None` if
    /// it is not one, or not allowed.
    fn access_hypervisor_csr(&mut self, trapframe: &mut Trapframe, inst: u32) -> Option<()> {
        let (csr, source, funct3, target) = (
            inst >> 20,
            inst >> 15 & 0x1f,
            inst >> 12 & 0x7,
            inst >> 7 & 0x1f,
        );
        let old = self.read_hypervisor_csr(csr)?;
        let operand = if funct3 & 0x4 != 0 {
            u64::from(source)
        } else {
            register(trapframe, source)
        };
        let new = match funct3 & 0x3 {
            1 => Some(operand),
            // Without a source, these only read.
            2 => (source != 0).then_some(old | operand),
            3 => (source != 0).then_some(old & !operand),
            _ => return None,
        };
        if let Some(new) = new {
            const READ_ONLY: u32 = 3;
            if csr >> 10 == READ_ONLY {
                return None;
            }
            self.write_hypervisor_csr(csr, new);
        }
        set_register(trapframe, target, old);
        Some(())
    }
}

fn register(trapframe: &Trapframe, index: u32) -> u64 {
    match index {
        0 => 0,
        index => trapframe.regs.reg[index as usize] as u64,
    }
}

fn set_register(trapframe: &mut Trapframe, index: u32, value: u64) {
    if index != 0 {
        trapframe.regs.reg[index as usize] = value as usize;
    }
}

/// Have the guest take a trap, as `GuestVcpu::trap_to_supervisor` does, and tell
/// it in shared memory if that ends a run of its guest.
pub(super) fn take_trap(vm: &Riscv64VmObject, guest: &mut GuestVcpu, pc: u64, trap: Trap) -> u64 {
    let was_virt = guest.nested.virt;
    let handler = guest.trap_to_supervisor(pc, trap);
    if was_virt {
        nacl::publish_exit(vm, guest);
    }
    handler
}

/// Deliver an interrupt that the hart would not, before `guest` is entered.
pub(super) fn deliver_interrupt(vm: &Riscv64VmObject, guest: &mut GuestVcpu, sip: u64) {
    if let Some(cause) = guest.undelivered_interrupt(sip) {
        let trap = Trap {
            cause: INTERRUPT | cause,
            ..Trap::default()
        };
        let pc = guest.get_pc();
        let handler = take_trap(vm, guest, pc, trap);
        guest.set_pc(handler);
    }
}

/// The access that a guest page fault was for.
fn faulting_access(cause: u64, walk: Option<bool>) -> Access {
    match (cause, walk) {
        (_, Some(true)) => Access::Write,
        (_, Some(false)) => Access::Read,
        (CAUSE_FETCH_GUEST_PAGE_FAULT, _) => Access::Execute,
        (CAUSE_LOAD_GUEST_PAGE_FAULT, _) => Access::Read,
        _ => Access::Write,
    }
}

/// The access fault for the access that a guest page fault was for.
fn access_fault(cause: u64) -> u64 {
    match cause {
        CAUSE_FETCH_GUEST_PAGE_FAULT => 1,
        CAUSE_LOAD_GUEST_PAGE_FAULT => 5,
        _ => 7,
    }
}

/// Handle an exception of the guest's guest. `None` if the hart can continue,
/// with whichever of them runs now.
pub(super) fn handle_guest_exception(
    vm: &Riscv64VmObject,
    guest: &mut GuestVcpu,
    trapframe: &mut Trapframe,
    cause: u64,
) -> Option<VmExit> {
    // What follows may use the hart's registers for a trap of its own.
    let pc = csr::read_sepc();
    let mut trap = Trap {
        cause,
        value: csr::read_stval(),
        guest_address: 0,
        instruction: csr::read_htinst(),
        is_guest_virtual: csr::read_hstatus() & HSTATUS_GVA != 0,
    };
    match cause {
        CAUSE_FETCH_GUEST_PAGE_FAULT
        | CAUSE_LOAD_GUEST_PAGE_FAULT
        | CAUSE_STORE_GUEST_PAGE_FAULT => {
            trap.guest_address = csr::read_htval();
            let walk = trap::implicit_access();
            let access = faulting_access(cause, walk);
            let hgatp = guest.nested.hgatp;
            match vm.resolve_nested_page(guest.id(), hgatp, trap::get_gpa(), access) {
                NestedPage::Mapped => return None,
                NestedPage::Exit(exit) => return Some(exit),
                NestedPage::Denied => {}
                // The guest gave its guest a device that the VMM emulates.
                NestedPage::Device(address)
                    if walk.is_none() && cause != CAUSE_FETCH_GUEST_PAGE_FAULT =>
                {
                    let is_write = access == Access::Write;
                    return trap::access_device(trapframe, address, is_write);
                }
                NestedPage::Device(_) | NestedPage::Unreachable => {
                    trap.cause = access_fault(cause);
                    trap.guest_address = 0;
                }
            }
        }
        CAUSE_VIRTUAL_INSTRUCTION => {
            if trap.value == 0 {
                trap.value = trap::read_guest_instruction(pc)?.into();
            }
            let is_wanted = guest.nested.hstatus & HSTATUS_VTW != 0;
            // Only we wanted this one.
            if trap.value == INST_WFI.into() && !is_wanted && guest.get_mode() == Mode::GuestKernel
            {
                trapframe.set_pc(pc.wrapping_add(4));
                return Some(VmExit::Wfi);
            }
        }
        // The hart was not told to delegate all that the guest wants to.
        _ if cause != CAUSE_ECALL_FROM_VS && guest.nested.hedeleg >> cause & 1 != 0 => {
            trapframe.set_pc(guest.enter_handler(pc, cause, trap.value));
            return None;
        }
        _ => {}
    }
    trapframe.set_pc(take_trap(vm, guest, pc, trap));
    None
}

/// Emulate an instruction of the guest's HS-mode or HU-mode that the hart does
/// not allow in the guest. `None` if it is illegal for the guest as well.
pub(super) fn emulate(
    vm: &Riscv64VmObject,
    guest: &mut GuestVcpu,
    translations: &mut TranslationOwner,
    trapframe: &mut Trapframe,
    inst: u32,
) -> Option<Option<VmExit>> {
    const SYSTEM: u32 = 0x73;
    const HFENCE_VVMA: u32 = 0x11;
    const HFENCE_GVMA: u32 = 0x31;
    if !guest.nested.enabled || inst & 0x7f != SYSTEM {
        return None;
    }
    let is_supervisor = guest.get_mode() == Mode::GuestKernel;
    let (funct7, rs2, rs1, funct3, rd) = (
        inst >> 25,
        inst >> 20 & 0x1f,
        inst >> 15 & 0x1f,
        inst >> 12 & 0x7,
        inst >> 7 & 0x1f,
    );
    match (funct3, funct7) {
        (4, _) if is_supervisor || guest.nested.hstatus & HSTATUS_HU != 0 => {
            let access = GuestAccess::decode(inst)?;
            return Some(access_guest_memory(
                vm,
                guest,
                translations,
                trapframe,
                access,
            ));
        }
        _ if !is_supervisor => return None,
        (0, _) if inst == INST_SRET => {
            trapframe.set_pc(guest.return_from_supervisor());
            return Some(None);
        }
        (0, HFENCE_VVMA) if rd == 0 => translations.expect_stale_guests(),
        (0, HFENCE_GVMA) if rd == 0 => {
            let page = register(trapframe, rs1) << 2 & !0xfff;
            vm.fence_own_shadows(
                guest.id(),
                (rs2 != 0).then(|| register(trapframe, rs2) & VMID_MASK),
                (rs1 != 0).then(|| (page, page.saturating_add(1 << 12))),
            );
        }
        (1..=3 | 5..=7, _) => {
            guest.access_hypervisor_csr(trapframe, inst)?;
            nacl::publish_csr(vm, guest, inst >> 20);
        }
        _ => return None,
    }
    trapframe.set_pc(trapframe.get_current_pc().wrapping_add(4));
    Some(None)
}

/// A load or store in the address space of the guest's guest: HLV, HLVX or HSV.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GuestAccess {
    kind: AccessKind,
    address: u32,
    /// The register loaded or stored.
    data: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccessKind {
    LoadByte,
    LoadByteUnsigned,
    LoadHalf,
    LoadHalfUnsigned,
    FetchHalf,
    LoadWord,
    LoadWordUnsigned,
    FetchWord,
    LoadDouble,
    StoreByte,
    StoreHalf,
    StoreWord,
    StoreDouble,
}

impl AccessKind {
    fn is_store(self) -> bool {
        matches!(
            self,
            Self::StoreByte | Self::StoreHalf | Self::StoreWord | Self::StoreDouble
        )
    }

    fn access(self) -> Access {
        match self {
            Self::FetchHalf | Self::FetchWord => Access::Execute,
            _ if self.is_store() => Access::Write,
            _ => Access::Read,
        }
    }

    /// Do the access on the hart, in the address space that its CSRs describe.
    fn perform(self, address: u64, value: u64) -> Result<u64, trap::AccessTrap> {
        use trap::guest_access;
        match self {
            Self::LoadByte => guest_access!("0x30, {value}, {address}, x0", address, value),
            Self::LoadByteUnsigned => guest_access!("0x30, {value}, {address}, x1", address, value),
            Self::LoadHalf => guest_access!("0x32, {value}, {address}, x0", address, value),
            Self::LoadHalfUnsigned => guest_access!("0x32, {value}, {address}, x1", address, value),
            Self::FetchHalf => guest_access!("0x32, {value}, {address}, x3", address, value),
            Self::LoadWord => guest_access!("0x34, {value}, {address}, x0", address, value),
            Self::LoadWordUnsigned => guest_access!("0x34, {value}, {address}, x1", address, value),
            Self::FetchWord => guest_access!("0x34, {value}, {address}, x3", address, value),
            Self::LoadDouble => guest_access!("0x36, {value}, {address}, x0", address, value),
            Self::StoreByte => guest_access!("0x31, x0, {address}, {value}", address, value),
            Self::StoreHalf => guest_access!("0x33, x0, {address}, {value}", address, value),
            Self::StoreWord => guest_access!("0x35, x0, {address}, {value}", address, value),
            Self::StoreDouble => guest_access!("0x37, x0, {address}, {value}", address, value),
        }
    }
}

impl GuestAccess {
    /// `inst` is a SYSTEM instruction with a funct3 of 4.
    fn decode(inst: u32) -> Option<Self> {
        use AccessKind::*;
        let (funct7, rs2, rd) = (inst >> 25, inst >> 20 & 0x1f, inst >> 7 & 0x1f);
        let kind = match (funct7, rs2) {
            (0x30, 0) => LoadByte,
            (0x30, 1) => LoadByteUnsigned,
            (0x32, 0) => LoadHalf,
            (0x32, 1) => LoadHalfUnsigned,
            (0x32, 3) => FetchHalf,
            (0x34, 0) => LoadWord,
            (0x34, 1) => LoadWordUnsigned,
            (0x34, 3) => FetchWord,
            (0x36, 0) => LoadDouble,
            (0x31, _) if rd == 0 => StoreByte,
            (0x33, _) if rd == 0 => StoreHalf,
            (0x35, _) if rd == 0 => StoreWord,
            (0x37, _) if rd == 0 => StoreDouble,
            _ => return None,
        };
        Some(Self {
            kind,
            address: inst >> 15 & 0x1f,
            data: if kind.is_store() { rs2 } else { rd },
        })
    }
}

fn access_guest_memory(
    vm: &Riscv64VmObject,
    guest: &mut GuestVcpu,
    translations: &mut TranslationOwner,
    trapframe: &mut Trapframe,
    access: GuestAccess,
) -> Option<VmExit> {
    /// More than the pages of a table walk, each of which may fault once.
    const ATTEMPTS: usize = 16;
    let pc = trapframe.get_current_pc();
    let address = register(trapframe, access.address);
    let value = register(trapframe, access.data);
    let hgatp = guest.nested.hgatp;
    if let Err(exit) = vm.load_translations(guest.id(), Some(hgatp), translations) {
        return Some(exit);
    }
    // The next guest entry loads these again.
    csr::write_vsatp(guest.vs_csrs().satp);
    csr::write_vsstatus(guest.vs_csrs().sstatus);
    let hstatus = csr::read_hstatus();
    csr::write_hstatus(hstatus & !HSTATUS_SPVP | guest.nested.hstatus & HSTATUS_SPVP);
    let mut result = Some(VmExit::HostInterrupt);
    for _ in 0..ATTEMPTS {
        let fault = match trap::with_guest_state(|| access.kind.perform(address, value)) {
            Ok(loaded) => {
                if !access.kind.is_store() {
                    set_register(trapframe, access.data, loaded);
                }
                trapframe.set_pc(pc.wrapping_add(4));
                result = None;
                break;
            }
            Err(fault) => fault,
        };
        let mut trap = Trap {
            cause: fault.cause,
            value: fault.value,
            is_guest_virtual: true,
            ..Trap::default()
        };
        if matches!(
            fault.cause,
            CAUSE_LOAD_GUEST_PAGE_FAULT | CAUSE_STORE_GUEST_PAGE_FAULT
        ) {
            let walk = trap::implicit_access_of(fault.instruction);
            let wanted = match walk {
                Some(true) => Access::Write,
                Some(false) => Access::Read,
                None => access.kind.access(),
            };
            let gpa = fault.guest_address << 2 | fault.value & 0x3;
            match vm.resolve_nested_page(guest.id(), hgatp, gpa, wanted) {
                NestedPage::Mapped => continue,
                NestedPage::Exit(exit) => {
                    result = Some(exit);
                    break;
                }
                NestedPage::Denied => {
                    trap.guest_address = fault.guest_address;
                    if walk.is_some() {
                        trap.instruction = fault.instruction;
                    }
                }
                NestedPage::Device(_) | NestedPage::Unreachable => {
                    trap.cause = access_fault(fault.cause);
                }
            }
        }
        trapframe.set_pc(take_trap(vm, guest, pc, trap));
        result = None;
        break;
    }
    csr::write_hstatus(hstatus);
    result
}

#[cfg(test)]
mod tests {
    use super::super::reg_index::reg;
    use super::*;

    fn hypervisor() -> GuestVcpu {
        let mut guest = GuestVcpu::new(0, 0);
        guest.nested = Nested::new(true);
        guest.set_reg(reg::STVEC, 0x8000_1000).unwrap();
        guest
    }

    fn enter_guest(guest: &mut GuestVcpu) {
        guest.write_hypervisor_csr(number::HSTATUS, HSTATUS_SPV);
        guest.set_reg(reg::SEPC, 0x4000).unwrap();
        guest.set_reg(reg::SSTATUS, SSTATUS_SPP).unwrap();
        assert_eq!(guest.return_from_supervisor(), 0x4000);
        assert!(guest.nested.virt);
    }

    #[test_case]
    fn sret_and_traps_change_between_the_guests() {
        let mut guest = hypervisor();
        guest.write_hypervisor_csr(number::HIDELEG, u64::MAX);
        guest.write_hypervisor_csr(number::VSSCRATCH, 7);
        guest.write_hypervisor_csr(number::VSIE, 1 << 5);
        guest.set_reg(reg::SSCRATCH, 5).unwrap();
        enter_guest(&mut guest);
        assert_eq!(guest.get_mode(), Mode::GuestKernel);
        assert_eq!(guest.get_reg(reg::SSCRATCH), Ok(7));
        assert_eq!(guest.sie(), 1 << 5);

        guest.set_reg(reg::SIE, 1 << 9).unwrap();
        let trap = Trap {
            cause: 21,
            value: 0x123,
            guest_address: 0x48,
            instruction: 0x3000,
            is_guest_virtual: true,
        };
        assert_eq!(guest.trap_to_supervisor(0x4004, trap), 0x8000_1000);
        assert!(!guest.nested.virt);
        assert_eq!(guest.get_reg(reg::SSCRATCH), Ok(5));
        assert_eq!(guest.get_reg(reg::SEPC), Ok(0x4004));
        assert_eq!(guest.get_reg(reg::SCAUSE), Ok(21));
        let mut read = |csr| guest.read_hypervisor_csr(csr).unwrap();
        assert_eq!(read(number::VSIE), 1 << 9);
        assert_eq!(read(number::HTVAL), 0x48);
        assert_eq!(read(number::HTINST), 0x3000);
        let from_guest = HSTATUS_SPV | HSTATUS_SPVP | HSTATUS_GVA;
        assert_eq!(read(number::HSTATUS), from_guest | HSTATUS_CONSTANT);
    }

    #[test_case]
    fn a_trap_of_the_hypervisor_itself_cancels_an_entry() {
        let mut guest = hypervisor();
        assert_eq!(guest.nested.hart_config(0), HartConfig::plain(0));
        guest.write_hypervisor_csr(number::HSTATUS, HSTATUS_SPV | HSTATUS_SPVP);
        let prepared = guest.nested.hart_config(0);
        assert_eq!(prepared.hedeleg, 0);
        assert_ne!(prepared.hstatus & HSTATUS_VTSR, 0);
        guest.trap_to_supervisor(0, Trap::default());
        assert_eq!(guest.nested.hart_config(0), HartConfig::plain(0));
        assert_eq!(guest.nested.hstatus, HSTATUS_SPVP);
    }

    #[test_case]
    fn interrupts_of_the_hypervisor_end_a_run_of_its_guest() {
        let mut guest = hypervisor();
        guest.set_reg(reg::SIE, 1 << 5).unwrap();
        // The hart delivers it.
        assert_eq!(guest.undelivered_interrupt(1 << 5), None);
        enter_guest(&mut guest);
        assert_eq!(guest.undelivered_interrupt(1 << 9), None);
        assert_eq!(guest.undelivered_interrupt(1 << 5), Some(5));
        assert!(guest.is_woken_by(1 << 5));
        assert!(!guest.is_woken_by(1 << 1));
    }

    #[test_case]
    fn guest_interrupts_go_where_hideleg_says() {
        let mut guest = hypervisor();
        guest.write_hypervisor_csr(number::HVIP, u64::MAX);
        guest.write_hypervisor_csr(number::HIDELEG, 1 << 2);
        guest.write_hypervisor_csr(number::HIE, 1 << 2 | 1 << 6);
        assert_eq!(guest.read_hypervisor_csr(number::VSIP), Some(1 << 1));
        assert_eq!(guest.read_hypervisor_csr(number::VSIE), Some(1 << 1));
        // SIE is off.
        assert_eq!(guest.undelivered_interrupt(0), None);
        enter_guest(&mut guest);
        assert_eq!(guest.undelivered_interrupt(0), Some(6));
        assert_eq!(guest.nested.hvip_for_entry(u64::MAX), 1 << 2);
        guest.nested.save_guest_hvip(0);
        assert_eq!(guest.nested.hvip, VS_INTERRUPTS & !VSSIP);
    }

    #[test_case]
    fn csr_instructions_reach_the_state_of_the_hypervisor() {
        let mut guest = hypervisor();
        let mut trapframe = Trapframe::new();
        trapframe.regs.reg[5] = 0x40;
        let mut run = |inst| {
            let done = guest.access_hypervisor_csr(&mut trapframe, inst);
            done.map(|()| trapframe.regs.reg[6])
        };
        let csrrw = |csr: u32| csr << 20 | 5 << 15 | 1 << 12 | 6 << 7 | 0x73;
        let csrrs = |csr: u32, rs1: u32| csr << 20 | rs1 << 15 | 2 << 12 | 6 << 7 | 0x73;
        let csrrci = |csr: u32, bits: u32| csr << 20 | bits << 15 | 7 << 12 | 6 << 7 | 0x73;
        assert_eq!(run(csrrw(number::HVIP)), Some(0));
        assert_eq!(run(csrrs(number::HIP, 0)), Some(0x40));
        assert_eq!(run(csrrw(number::VSCAUSE)), Some(0));
        assert_eq!(run(csrrci(number::VSCAUSE, 0x1f)), Some(0x40));
        assert_eq!(run(csrrs(number::HGEIP, 0)), Some(0));
        assert_eq!(run(csrrw(number::HGEIP)), None);
        // vstimecmp, which only Sstc has.
        assert_eq!(run(csrrs(0x24d, 0)), None);
    }

    #[test_case]
    fn hypervisor_loads_and_stores_decode() {
        let encode = |funct7: u32, rs2: u32, rd: u32| {
            funct7 << 25 | rs2 << 20 | 10 << 15 | 4 << 12 | rd << 7 | 0x73
        };
        let access = |kind, data| {
            Some(GuestAccess {
                kind,
                address: 10,
                data,
            })
        };
        for (inst, expected) in [
            (encode(0x32, 3, 11), access(AccessKind::FetchHalf, 11)),
            (
                encode(0x34, 1, 11),
                access(AccessKind::LoadWordUnsigned, 11),
            ),
            (encode(0x36, 0, 11), access(AccessKind::LoadDouble, 11)),
            (encode(0x37, 12, 0), access(AccessKind::StoreDouble, 12)),
            (encode(0x36, 1, 11), None),
            (encode(0x37, 12, 1), None),
        ] {
            assert_eq!(GuestAccess::decode(inst), expected, "{inst:#x}");
        }
    }
}
