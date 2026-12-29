//! General-purpose registers, control registers and model-specific registers.

use core::arch::asm;

/// General-purpose registers in the order the trap entry pushes them.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IntRegisters {
    pub r15: usize,
    pub r14: usize,
    pub r13: usize,
    pub r12: usize,
    pub rbp: usize,
    pub rbx: usize,
    pub r11: usize,
    pub r10: usize,
    pub r9: usize,
    pub r8: usize,
    pub rax: usize,
    pub rcx: usize,
    pub rdx: usize,
    pub rsi: usize,
    pub rdi: usize,
}

impl IntRegisters {
    pub const fn new() -> Self {
        Self {
            r15: 0,
            r14: 0,
            r13: 0,
            r12: 0,
            rbp: 0,
            rbx: 0,
            r11: 0,
            r10: 0,
            r9: 0,
            r8: 0,
            rax: 0,
            rcx: 0,
            rdx: 0,
            rsi: 0,
            rdi: 0,
        }
    }

    pub fn get_return_value(&self) -> usize {
        self.rax
    }

    pub fn set_return_value(&mut self, value: usize) {
        self.rax = value;
    }

    /// Syscall argument `index`. `SYSCALL` overwrites RCX, so argument 3 is
    /// in R10. For arguments 0 to 2, and 4 and 5, this is also where the
    /// function-call convention puts them.
    pub fn get_arg(&self, index: usize) -> usize {
        match index {
            0 => self.rdi,
            1 => self.rsi,
            2 => self.rdx,
            3 => self.r10,
            4 => self.r8,
            5 => self.r9,
            _ => 0,
        }
    }

    pub fn set_arg(&mut self, index: usize, value: usize) {
        match index {
            0 => self.rdi = value,
            1 => self.rsi = value,
            2 => self.rdx = value,
            3 => self.r10 = value,
            4 => self.r8 = value,
            5 => self.r9 = value,
            _ => {}
        }
    }
}

impl Default for IntRegisters {
    fn default() -> Self {
        Self::new()
    }
}

pub const IA32_APIC_BASE: u32 = 0x1b;
pub const IA32_PAT: u32 = 0x277;
pub const IA32_TSC_DEADLINE: u32 = 0x6e0;
pub const IA32_EFER: u32 = 0xc000_0080;
pub const IA32_STAR: u32 = 0xc000_0081;
pub const IA32_LSTAR: u32 = 0xc000_0082;
pub const IA32_CSTAR: u32 = 0xc000_0083;
pub const IA32_FMASK: u32 = 0xc000_0084;
pub const IA32_FS_BASE: u32 = 0xc000_0100;
pub const IA32_GS_BASE: u32 = 0xc000_0101;
pub const IA32_KERNEL_GS_BASE: u32 = 0xc000_0102;

pub const EFER_SCE: u64 = 1 << 0;
pub const EFER_NXE: u64 = 1 << 11;

pub const CR0_MP: usize = 1 << 1;
pub const CR0_EM: usize = 1 << 2;
pub const CR0_TS: usize = 1 << 3;
pub const CR0_NE: usize = 1 << 5;
pub const CR0_WP: usize = 1 << 16;
pub const CR0_NW: usize = 1 << 29;
pub const CR0_CD: usize = 1 << 30;

pub const CR4_PGE: usize = 1 << 7;
pub const CR4_OSFXSR: usize = 1 << 9;
pub const CR4_OSXMMEXCPT: usize = 1 << 10;
pub const CR4_FSGSBASE: usize = 1 << 16;
pub const CR4_PCIDE: usize = 1 << 17;
pub const CR4_OSXSAVE: usize = 1 << 18;
pub const CR4_SMEP: usize = 1 << 20;
pub const CR4_SMAP: usize = 1 << 21;

pub const RFLAGS_CF: usize = 1 << 0;
pub const RFLAGS_RESERVED: usize = 1 << 1;
pub const RFLAGS_PF: usize = 1 << 2;
pub const RFLAGS_AF: usize = 1 << 4;
pub const RFLAGS_ZF: usize = 1 << 6;
pub const RFLAGS_SF: usize = 1 << 7;
pub const RFLAGS_TF: usize = 1 << 8;
pub const RFLAGS_IF: usize = 1 << 9;
pub const RFLAGS_DF: usize = 1 << 10;
pub const RFLAGS_OF: usize = 1 << 11;
pub const RFLAGS_IOPL: usize = 3 << 12;
pub const RFLAGS_NT: usize = 1 << 14;
pub const RFLAGS_RF: usize = 1 << 16;
pub const RFLAGS_AC: usize = 1 << 18;

/// Flags user code may choose. Everything else in a user frame is the kernel's.
pub const RFLAGS_USER: usize =
    RFLAGS_CF | RFLAGS_PF | RFLAGS_AF | RFLAGS_ZF | RFLAGS_SF | RFLAGS_DF | RFLAGS_OF;

/// Read a model-specific register.
///
/// # Safety
/// The register must exist on this CPU.
#[inline]
pub unsafe fn rdmsr(msr: u32) -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: the caller vouches for the register.
    unsafe {
        asm!("rdmsr", in("ecx") msr, out("eax") low, out("edx") high,
            options(nostack, preserves_flags))
    };
    (high as u64) << 32 | low as u64
}

/// Write a model-specific register.
///
/// # Safety
/// The register must exist, and the value must keep the kernel's assumptions.
#[inline]
pub unsafe fn wrmsr(msr: u32, value: u64) {
    // SAFETY: the caller vouches for the register and the value.
    unsafe {
        asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32,
            options(nostack, preserves_flags))
    };
}

macro_rules! control_register {
    ($read:ident, $write:ident, $name:literal) => {
        #[inline(always)]
        pub fn $read() -> usize {
            let value: usize;
            // SAFETY: reading a control register has no side effect.
            unsafe { asm!(concat!("mov {}, ", $name), out(reg) value, options(nostack, preserves_flags)) };
            value
        }

        /// # Safety
        /// The value must keep the kernel's assumptions about this register.
        #[inline(always)]
        pub unsafe fn $write(value: usize) {
            // SAFETY: the caller vouches for the value.
            unsafe { asm!(concat!("mov ", $name, ", {}"), in(reg) value, options(nostack, preserves_flags)) };
        }
    };
}

control_register!(read_cr0, write_cr0, "cr0");
control_register!(read_cr2, write_cr2, "cr2");
control_register!(read_cr3, write_cr3, "cr3");
control_register!(read_cr4, write_cr4, "cr4");

/// CPUID leaf `leaf`, subleaf `subleaf`; zeros if the CPU does not have the leaf.
pub fn cpuid(leaf: u32, subleaf: u32) -> core::arch::x86_64::CpuidResult {
    use core::arch::x86_64::{__cpuid, __cpuid_count, CpuidResult};
    let maximum = __cpuid(leaf & 0x8000_0000).eax;
    if leaf > maximum {
        return CpuidResult {
            eax: 0,
            ebx: 0,
            ecx: 0,
            edx: 0,
        };
    }
    __cpuid_count(leaf, subleaf)
}

/// The time-stamp counter, ordered after earlier loads.
#[inline]
pub fn rdtsc() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: SSE2 is part of x86-64, so LFENCE exists, and the kernel never
    // sets CR4.TSD.
    unsafe {
        asm!("lfence", "rdtsc", out("eax") low, out("edx") high,
            options(nomem, nostack, preserves_flags))
    };
    (high as u64) << 32 | low as u64
}
