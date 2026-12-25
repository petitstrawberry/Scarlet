//! Saved user-visible CPU state of a task.

use super::descriptors::{KERNEL_CS, KERNEL_SS, USER_CS, USER_SS};
use super::fpu::FpuContext;
use super::registers::{IntRegisters, RFLAGS_IF, RFLAGS_RESERVED};
use crate::arch::{Mode, Trapframe};

#[derive(Debug, Clone)]
pub struct Vcpu {
    pub iregs: IntRegisters,
    /// x87 and SSE state.
    pub fpu: FpuContext,
    /// Whether the task has such state: user tasks do, kernel tasks do not.
    pub fpu_used: bool,
    sp: usize,
    pc: u64,
    rflags: usize,
    fs_base: usize,
    asid: usize,
    mode: Mode,
}

impl Vcpu {
    pub fn new(mode: Mode) -> Self {
        let user = matches!(mode, Mode::User | Mode::GuestUser);
        Self {
            iregs: IntRegisters::new(),
            fpu: FpuContext::new(),
            fpu_used: user,
            sp: 0,
            pc: if user { 0x10000 } else { 0 },
            rflags: if user {
                RFLAGS_RESERVED | RFLAGS_IF
            } else {
                RFLAGS_RESERVED
            },
            fs_base: 0,
            asid: 0,
            mode,
        }
    }

    pub fn set_asid(&mut self, asid: usize) {
        self.asid = asid;
    }

    pub fn set_pc(&mut self, pc: u64) {
        self.pc = pc;
    }

    pub fn get_pc(&self) -> u64 {
        self.pc
    }

    pub fn set_sp(&mut self, sp: usize) {
        self.sp = sp;
    }

    pub fn get_sp(&self) -> usize {
        self.sp
    }

    pub fn set_return_value(&mut self, value: usize) {
        self.iregs.set_return_value(value);
    }

    pub fn get_mode(&self) -> Mode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    pub fn reset_iregs(&mut self) {
        self.iregs = IntRegisters::new();
    }

    /// Give a new program the x87 and SSE state it starts with.
    pub fn reset_fpu(&mut self) {
        self.fpu = FpuContext::new();
    }

    pub fn copy_iregs_to(&self, iregs: &mut IntRegisters) {
        *iregs = self.iregs;
    }

    pub fn copy_iregs_from(&mut self, iregs: &IntRegisters) {
        self.iregs = *iregs;
    }

    /// Copy everything a forked task inherits. The address space and the mode
    /// belong to `other`.
    pub fn clone_to(&self, other: &mut Vcpu) {
        other.iregs = self.iregs;
        other.fpu = self.fpu.clone();
        other.fpu_used = self.fpu_used;
        other.sp = self.sp;
        other.pc = self.pc;
        other.rflags = self.rflags;
        other.fs_base = self.fs_base;
    }

    /// Take over the state of a trapframe. It may be one of kernel mode: an
    /// interrupt that ends the wait of the idle task schedules from there.
    pub fn store(&mut self, trapframe: &Trapframe) {
        self.iregs = trapframe.regs;
        self.sp = trapframe.rsp;
        self.pc = trapframe.rip as u64;
        self.rflags = trapframe.rflags;
        self.fs_base = trapframe.fs_base;
    }

    /// Write the state to a trapframe.
    pub fn switch(&mut self, trapframe: &mut Trapframe) {
        trapframe.regs = self.iregs;
        trapframe.rsp = self.sp;
        trapframe.rip = self.pc as usize;
        trapframe.rflags = self.rflags;
        trapframe.fs_base = self.fs_base;
        let (cs, ss) = match self.mode {
            Mode::User | Mode::GuestUser => (USER_CS, USER_SS),
            Mode::Kernel | Mode::GuestKernel => (KERNEL_CS, KERNEL_SS),
        };
        trapframe.cs = cs as usize;
        trapframe.ss = ss as usize;
    }

    /// The thread pointer, which is the FS base.
    pub fn get_tls_pointer(&self) -> usize {
        self.fs_base
    }

    pub fn set_tls_pointer(&mut self, ptr: usize) {
        self.fs_base = super::user_fs_base(ptr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn an_interrupted_kernel_frame_round_trips() {
        let mut frame = Trapframe::new();
        frame.regs.rdi = 1;
        frame.regs.r15 = 2;
        frame.rip = 0xffff_ffff_8000_1234;
        frame.rsp = 0xffff_ffff_a000_0ff0;
        frame.rflags = RFLAGS_RESERVED | RFLAGS_IF;
        frame.cs = KERNEL_CS as usize;
        frame.ss = KERNEL_SS as usize;
        let mut vcpu = Vcpu::new(Mode::Kernel);
        vcpu.store(&frame);
        let mut restored = Trapframe::new();
        vcpu.switch(&mut restored);
        assert_eq!(restored.regs, frame.regs);
        assert_eq!(
            (
                restored.rip,
                restored.rsp,
                restored.rflags,
                restored.cs,
                restored.ss
            ),
            (frame.rip, frame.rsp, frame.rflags, frame.cs, frame.ss),
        );
    }
}
