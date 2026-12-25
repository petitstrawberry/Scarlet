//! Guest VCPU state for Type-2 hypervisor

use crate::arch::hv::csr::{GuestCsrState, write_hstatus, write_vsatp};
use crate::arch::riscv::fpu::{self, FpuContext, VectorContext};
use crate::arch::riscv::{IntRegisters, Mode, Trapframe};
use crate::arch::vcpu::Vcpu;
use alloc::boxed::Box;

use super::csr;
use super::nested::{Nested, Trap};
use super::reg_index::reg;

#[repr(C)]
#[derive(Debug, Clone)]
pub struct GuestVcpu {
    pub(super) iregs: IntRegisters,
    pub(super) csrs: GuestCsrState,
    pc: u64,
    fpu: FpuContext,
    fpu_used: bool,
    vector: Option<Box<VectorContext>>,
    vector_used: bool,
    asid: usize,
    pub(super) mode: Mode,
    vm_id: u32,
    vcpu_id: u32,
    sbi_timer_next_event: u64,
    scounteren: u64,
    senvcfg: u64,
    pub(super) nested: Nested,
}

impl GuestVcpu {
    pub fn new(vm_id: u32, vcpu_id: u32) -> Self {
        Self {
            iregs: IntRegisters::new(),
            fpu: FpuContext::new(),
            fpu_used: false,
            vector: None,
            vector_used: false,
            pc: 0,
            asid: 0,
            mode: Mode::GuestKernel,
            csrs: GuestCsrState::default(),
            vm_id,
            vcpu_id,
            sbi_timer_next_event: u64::MAX,
            // The time, as the host lets the guest read it.
            scounteren: 0x2,
            senvcfg: 0,
            nested: Nested::new(true),
        }
    }

    /// The state in which firmware starts a hart, apart from its registers.
    pub fn reset(&mut self) {
        let has_hypervisor_extension = self.nested.enabled;
        *self = Self::new(self.vm_id, self.vcpu_id);
        self.nested.enabled = has_hypervisor_extension;
    }

    pub(super) fn id(&self) -> u32 {
        self.vcpu_id
    }

    /// Whether the guest can be a hypervisor. This also resets what it has done
    /// as one.
    pub(super) fn set_hypervisor_extension(&mut self, enabled: bool) {
        self.nested = Nested::new(enabled);
    }

    /// Exchange the CSRs that guest and host share with the ones on the hart.
    pub fn swap_shared_csrs(&mut self) {
        let hart = (csr::read_scounteren(), csr::read_senvcfg());
        csr::write_scounteren(self.scounteren);
        csr::write_senvcfg(self.senvcfg);
        (self.scounteren, self.senvcfg) = hart;
    }

    /// Have the guest take an exception at its current instruction, as the hart
    /// would. `trapframe` is that of its last exit.
    pub fn take_exception(&mut self, trapframe: &mut Trapframe, cause: u64, value: u64) {
        let trap = Trap {
            cause,
            value,
            ..Trap::default()
        };
        let handler = self.trap_to_supervisor(trapframe.get_current_pc(), trap);
        trapframe.set_pc(handler);
    }

    pub fn store(&mut self, vcpu: &Vcpu) {
        self.iregs = vcpu.iregs;
        #[cfg(feature = "user-fpu")]
        {
            self.fpu_used = vcpu.fpu_used;
            if vcpu.fpu_used {
                self.fpu = vcpu.fpu.clone();
            }
        }
        #[cfg(feature = "user-vector")]
        {
            self.vector_used = vcpu.vector_used;
            if vcpu.vector_used {
                self.vector = vcpu.vector.clone();
            }
        }
        self.pc = vcpu.get_pc();
        self.mode = vcpu.get_mode();
    }

    pub fn switch(&mut self, trapframe: &mut Trapframe) {
        trapframe.regs = self.iregs;
        trapframe.set_pc(self.pc);
    }

    /// Takes over the registers of a trapframe, which the handling of an exit
    /// may have changed after `save`.
    pub fn save_trapframe(&mut self, trapframe: &Trapframe) {
        self.iregs = trapframe.regs;
        self.pc = trapframe.get_current_pc();
    }

    pub fn save(&mut self, trapframe: &Trapframe) {
        self.save_trapframe(trapframe);
        self.csrs = GuestCsrState::save();
        // TODO: Refactor SPP handling to avoid this hack. We need to determine the guest mode based on the SPP bit in sstatus, but we can't read sstatus until we've saved the guest CSRs. For now, we'll just set the mode based on the previous mode before trap entry, which should be correct for most cases. (Issue #383)
        self.mode = match crate::arch::riscv::trap::prev_mode() {
            crate::arch::riscv::trap::PRIV_U_MODE => Mode::GuestUser,
            crate::arch::riscv::trap::PRIV_S_MODE => Mode::GuestKernel,
            _ => Mode::GuestKernel,
        };
    }

    /// Loads the guest's FP and vector registers into the hart. They stay there
    /// across exits that are handled in the kernel, until `save_fp`.
    ///
    /// The host's sstatus.FS and VS apply to a guest too, so this enables what
    /// the guest may use, from its first entry on.
    pub fn load_fp(&mut self) {
        if crate::arch::user_fpu_enabled() {
            fpu::enable_fpu();
            // SAFETY: the FPU has just been enabled.
            unsafe { self.fpu.restore() };
            fpu::mark_fpu_clean();
        } else {
            fpu::disable_fpu();
        }
        if crate::arch::user_vector_enabled() {
            let vector = self
                .vector
                .get_or_insert_with(|| Box::new(VectorContext::new()));
            fpu::enable_vector();
            // SAFETY: the vector unit has just been enabled.
            unsafe { vector.restore() };
            fpu::mark_vector_clean();
        } else {
            fpu::disable_vector();
        }
    }

    /// Saves the guest's FP and vector registers if it changed them, and
    /// disables both units.
    pub fn save_fp(&mut self) {
        if fpu::is_fpu_dirty() {
            // SAFETY: a dirty FPU is enabled.
            unsafe { self.fpu.save() };
            self.fpu_used = true;
        }
        if fpu::is_vector_dirty()
            && let Some(vector) = &mut self.vector
        {
            // SAFETY: a dirty vector unit is enabled.
            unsafe { vector.save() };
            self.vector_used = true;
        }
        fpu::disable_fpu();
        fpu::disable_vector();
    }

    pub fn get_mmio_data(&self, reg: usize, size: u8) -> u64 {
        if reg == 0 {
            return 0;
        }
        let val = self.get_gpr(reg);
        match size {
            1 => val & 0xFF,
            2 => val & 0xFFFF,
            4 => val & 0xFFFFFFFF,
            _ => val,
        }
    }

    pub fn set_mmio_data(&mut self, reg: usize, size: u8, data: u64) {
        if reg == 0 {
            return;
        }
        let mask = match size {
            1 => 0xFF,
            2 => 0xFFFF,
            4 => 0xFFFFFFFF,
            _ => !0,
        };
        let old = self.get_gpr(reg);
        let new = (old & !mask) | (data & mask);
        self.set_gpr(reg, new);
    }

    pub fn set_pc(&mut self, pc: u64) {
        self.pc = pc;
    }
    pub fn get_pc(&self) -> u64 {
        self.pc
    }
    pub fn set_asid(&mut self, asid: usize) {
        self.asid = asid;
    }
    pub fn get_asid(&self) -> usize {
        self.asid
    }
    pub fn get_mode(&self) -> Mode {
        self.mode
    }
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    /// The guest's `sie`, as of its last exit.
    pub fn sie(&self) -> u64 {
        self.csrs.sie
    }

    pub fn sbi_timer_next_event(&self) -> u64 {
        self.sbi_timer_next_event
    }

    pub fn set_sbi_timer_next_event(&mut self, next_event: u64) {
        self.sbi_timer_next_event = next_event;
    }

    pub fn clear_sbi_timer_next_event(&mut self) {
        self.sbi_timer_next_event = u64::MAX;
    }

    pub fn get_gpr(&self, index: usize) -> u64 {
        if index < 32 {
            self.iregs.reg[index] as u64
        } else {
            0
        }
    }

    pub fn set_gpr(&mut self, index: usize, value: u64) {
        if index < 32 {
            self.iregs.reg[index] = value as usize;
        }
    }

    pub fn get_reg(&self, index: usize) -> Result<u64, &'static str> {
        match index {
            reg::PC => Ok(self.pc),
            i if i < 32 => Ok(self.iregs.reg[i] as u64),
            reg::SSTATUS => Ok(self.csrs.sstatus),
            reg::SEPC => Ok(self.csrs.sepc),
            reg::SCAUSE => Ok(self.csrs.scause),
            reg::STVAL => Ok(self.csrs.stval),
            reg::STVEC => Ok(self.csrs.stvec),
            reg::SATP => Ok(self.csrs.satp),
            reg::SSCRATCH => Ok(self.csrs.sscratch),
            reg::SIE => Ok(self.csrs.sie),
            reg::SCOUNTEREN => Ok(self.scounteren),
            reg::SENVCFG => Ok(self.senvcfg),
            i if reg::IS_FREG(i) => {
                let fidx = (i - reg::FREG_BASE) as usize;
                if fidx < 32 {
                    Ok(self.fpu.f[fidx])
                } else {
                    Err("Invalid FPR index")
                }
            }
            reg::FCSR => Ok(self.fpu.fcsr as u64),
            _ => Err("Invalid register index"),
        }
    }

    pub fn set_reg(&mut self, index: usize, value: u64) -> Result<(), &'static str> {
        // crate::println!("[GuestVcpu::set_reg] index={} value={:#x}", index, value);
        match index {
            reg::PC => {
                self.pc = value;
                // crate::println!("[GuestVcpu::set_reg] PC set to {:#x}", self.pc);
                Ok(())
            }
            i if i < 32 => {
                self.iregs.reg[i] = value as usize;
                // crate::println!(
                //     "[GuestVcpu::set_reg] reg[{}] = {:#x}",
                //     i,
                //     self.iregs.reg[i as usize]
                // );
                Ok(())
            }
            reg::SSTATUS => {
                self.csrs.sstatus = value;
                Ok(())
            }
            reg::SEPC => {
                self.csrs.sepc = value;
                Ok(())
            }
            reg::SCAUSE => {
                self.csrs.scause = value;
                Ok(())
            }
            reg::STVAL => {
                self.csrs.stval = value;
                Ok(())
            }
            reg::STVEC => {
                self.csrs.stvec = value;
                Ok(())
            }
            reg::SATP => {
                self.csrs.satp = value;
                Ok(())
            }
            reg::SSCRATCH => {
                self.csrs.sscratch = value;
                Ok(())
            }
            reg::SIE => {
                self.csrs.sie = value;
                Ok(())
            }
            reg::SCOUNTEREN => {
                self.scounteren = value;
                Ok(())
            }
            reg::SENVCFG => {
                self.senvcfg = value;
                Ok(())
            }
            i if reg::IS_FREG(i) => {
                let fidx = (i - reg::FREG_BASE) as usize;
                if fidx < 32 {
                    self.fpu.f[fidx] = value;
                    self.fpu_used = true;
                    Ok(())
                } else {
                    Err("Invalid FPR index")
                }
            }
            reg::FCSR => {
                self.fpu.fcsr = value as u32;
                self.fpu_used = true;
                Ok(())
            }
            _ => Err("Invalid register index"),
        }
    }

    pub fn clone_to(&self, other: &mut GuestVcpu) {
        other.iregs = self.iregs;
        other.fpu = self.fpu.clone();
        other.fpu_used = self.fpu_used;
        other.vector = self.vector.clone();
        other.vector_used = self.vector_used;
        other.pc = self.pc;
        other.asid = self.asid;
        other.mode = self.mode;
        other.csrs = self.csrs;
        other.sbi_timer_next_event = self.sbi_timer_next_event;
        other.scounteren = self.scounteren;
        other.senvcfg = self.senvcfg;
        other.nested = self.nested.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn exceptions_enter_the_handler_of_the_guest() {
        const SIE: u64 = 1 << 1;
        const SPIE: u64 = 1 << 5;
        const SPP: u64 = 1 << 8;
        let mut guest = GuestVcpu::new(0, 0);
        guest.set_mode(Mode::GuestUser);
        guest.set_reg(reg::STVEC, 0x8000_1001).unwrap();
        guest.set_reg(reg::SSTATUS, SIE | SPP).unwrap();
        let mut trapframe = Trapframe::new();
        trapframe.set_pc(0x1234);
        guest.take_exception(&mut trapframe, 2, 0xc000_2573);
        assert_eq!(trapframe.get_current_pc(), 0x8000_1000);
        assert_eq!(guest.get_mode(), Mode::GuestKernel);
        assert_eq!(guest.get_reg(reg::SSTATUS), Ok(SPIE));
        assert_eq!(guest.get_reg(reg::SEPC), Ok(0x1234));
        assert_eq!(guest.get_reg(reg::SCAUSE), Ok(2));
        assert_eq!(guest.get_reg(reg::STVAL), Ok(0xc000_2573));
        guest.take_exception(&mut trapframe, 2, 0);
        assert_eq!(guest.get_reg(reg::SSTATUS), Ok(SPP));
    }
}
