//! User x87 and SSE state.
//!
//! The kernel is built without floating point, so the registers always hold
//! the state of the task that runs, or last ran, on this CPU. Every user
//! program uses SSE2, so the state is switched eagerly and CR0.TS stays clear.

use core::arch::asm;
use core::sync::atomic::{AtomicU8, Ordering};

use super::registers::cpuid;
use super::vcpu::Vcpu;

const FCW_DEFAULT: u16 = 0x037f;
const MXCSR_DEFAULT: u32 = 0x1f80;

/// Whether FXSAVE and FXRSTOR leave out the addresses of the last x87
/// instruction and its operand unless an exception is pending. AMD CPUs did so
/// before they got the feature bit that denies it.
fn fxrstor_keeps_x87_pointers() -> bool {
    const UNKNOWN: u8 = 0;
    const NO: u8 = 1;
    const YES: u8 = 2;
    static ANSWER: AtomicU8 = AtomicU8::new(UNKNOWN);
    match ANSWER.load(Ordering::Relaxed) {
        UNKNOWN => {
            let vendor = cpuid(0, 0);
            let amd = [*b"Auth", *b"Hygo"]
                .iter()
                .any(|name| vendor.ebx == u32::from_le_bytes(*name));
            let keeps = amd && cpuid(0x8000_0008, 0).ebx & 1 << 2 == 0;
            ANSWER.store(if keeps { YES } else { NO }, Ordering::Relaxed);
            keeps
        }
        answer => answer == YES,
    }
}

/// Replace the addresses of the last x87 instruction and its operand, which
/// belong to another program, by ones in the kernel image. Destroys the x87
/// registers.
fn overwrite_x87_pointers() {
    static OPERAND: u32 = 0;
    // SAFETY: the caller loads new x87 registers next. FNCLEX drops a pending
    // exception, which the instructions after it would raise.
    unsafe {
        asm!(
            "fnclex",
            "emms",
            "fild dword ptr [{}]",
            in(reg) &raw const OPERAND,
            options(nostack, readonly)
        )
    };
}

/// An FXSAVE image.
#[repr(C, align(16))]
#[derive(Clone)]
pub struct FpuContext {
    bytes: [u8; 512],
}

impl core::fmt::Debug for FpuContext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FpuContext").finish_non_exhaustive()
    }
}

impl FpuContext {
    /// Size of the image.
    pub const SIZE: usize = 512;

    /// The state a program starts with: all exceptions masked, registers zero.
    pub const fn new() -> Self {
        let mut bytes = [0; 512];
        let fcw = FCW_DEFAULT.to_le_bytes();
        bytes[0] = fcw[0];
        bytes[1] = fcw[1];
        let mxcsr = MXCSR_DEFAULT.to_le_bytes();
        let mut index = 0;
        while index < 4 {
            bytes[24 + index] = mxcsr[index];
            index += 1;
        }
        Self { bytes }
    }

    pub fn as_bytes(&self) -> &[u8; Self::SIZE] {
        &self.bytes
    }

    /// Take an image that user code could change.
    pub fn from_untrusted(mut bytes: [u8; Self::SIZE]) -> Self {
        // Loading a reserved bit of MXCSR would fault. The low 16 bits have
        // meanings on every CPU, but for the sixth, which came with SSE2.
        bytes[26] = 0;
        bytes[27] = 0;
        Self { bytes }
    }

    /// Save this CPU's x87 and SSE registers.
    pub fn save(&mut self) {
        // SAFETY: the image is 512 bytes and 16-byte aligned, and CR4.OSFXSR
        // is set on every CPU.
        unsafe { asm!("fxsave64 [{}]", in(reg) &raw mut self.bytes, options(nostack)) };
    }

    /// Load this CPU's x87 and SSE registers.
    pub fn restore(&self) {
        if fxrstor_keeps_x87_pointers() {
            overwrite_x87_pointers();
        }
        // SAFETY: every constructor produces an image without a reserved MXCSR
        // bit.
        unsafe {
            asm!("fxrstor64 [{}]", in(reg) &raw const self.bytes, options(nostack, readonly))
        };
    }
}

impl Default for FpuContext {
    fn default() -> Self {
        Self::new()
    }
}

/// Save the state of the task this CPU switches away from.
#[inline]
pub fn kernel_switch_out_user_fpu(vcpu: &mut Vcpu) {
    if vcpu.fpu_used {
        vcpu.fpu.save();
    }
}

/// Load the state of the task this CPU switches to.
#[inline]
pub fn kernel_switch_in_user_fpu(vcpu: &mut Vcpu) {
    if vcpu.fpu_used {
        vcpu.fpu.restore();
    }
}

/// There is no separate vector state.
#[inline]
pub fn kernel_switch_out_user_vector(_cpu_id: usize, _task_id: usize, _vcpu: &mut Vcpu) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn an_image_from_user_memory_can_be_loaded() {
        FpuContext::from_untrusted([0xff; FpuContext::SIZE]).restore();
        FpuContext::new().restore();
    }

    #[test_case]
    fn fpu_state_survives_a_round_trip() {
        let mut image = FpuContext::new();
        // XMM0 to XMM15 start at offset 160.
        for (index, byte) in image.bytes[160..416].iter_mut().enumerate() {
            *byte = index as u8 ^ 0xa5;
        }
        overwrite_x87_pointers();
        image.restore();
        let mut saved = FpuContext::new();
        saved.save();
        FpuContext::new().restore();
        assert_eq!(saved.bytes[160..416], image.bytes[160..416]);
        assert_eq!(saved.bytes[0..2], FCW_DEFAULT.to_le_bytes());
        assert_eq!(saved.bytes[24..28], MXCSR_DEFAULT.to_le_bytes());
    }
}
