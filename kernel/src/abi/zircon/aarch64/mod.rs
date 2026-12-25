//! What the Zircon ABI has to know about AArch64.

use super::generic::process::Registers;
pub(super) use crate::arch::dcache_line_size;
use crate::arch::{Trapframe, vcpu::Vcpu};

pub(super) const NAME: &str = "fuchsia-aarch64";
/// The architecture in ELF headers (`EM_AARCH64`).
pub(super) const MACHINE: u16 = 183;
/// Where Zircon's user address space starts.
pub(super) const USER_BASE: usize = 0x20_0000;

/// Bytes of code per system call in the vDSO.
pub(super) const VDSO_ENTRY: usize = 16;
/// Where in them the program enters the kernel.
pub(super) const VDSO_CALL: usize = 4;
/// How many system calls [`vdso_entry`] can tell apart.
pub(super) const VDSO_CALLS: usize = 1 << 16;

/// The vDSO's function for the system call `number`.
pub(super) fn vdso_entry(number: usize) -> [u8; VDSO_ENTRY] {
    let mut code = [0; VDSO_ENTRY];
    let words: [u32; 3] = [
        0xd280_0008 | (number as u32) << 5, // mov x8, #number
        0xd400_0001,                        // svc #0
        0xd65f_03c0,                        // ret
    ];
    for (bytes, word) in code.chunks_exact_mut(4).zip(words) {
        bytes.copy_from_slice(&word.to_le_bytes());
    }
    code
}

/// The arguments of the system call that `frame` makes.
pub(super) fn arguments(frame: &Trapframe) -> [usize; 8] {
    core::array::from_fn(|index| frame.get_arg(index))
}

/// Let a thread start with `registers` and zeros in the others.
pub(super) fn set_registers(vcpu: &mut Vcpu, registers: &Registers) {
    vcpu.reset_iregs();
    vcpu.set_tls_pointer(registers.tls);
    vcpu.set_tpidrro_el0(0);
    vcpu.set_pc(registers.entry as u64);
    vcpu.set_sp(registers.stack);
    vcpu.iregs.reg[..2].copy_from_slice(&registers.arguments);
    vcpu.iregs.reg[18] = registers.abi;
}

/// What `ZX_FEATURE_KIND_CPU` says: that features are known, and that there are
/// floating point and SIMD.
pub(super) fn cpu_features() -> u32 {
    if cfg!(feature = "user-fpu") { 0b111 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn an_entry_makes_its_call_and_returns() {
        let entry = vdso_entry(0x1234);
        let word = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap());
        assert_eq!(word(0), 0xd282_4688);
        assert_eq!(word(VDSO_CALL), 0xd400_0001);
        assert_eq!(word(8), 0xd65f_03c0);
    }
}
