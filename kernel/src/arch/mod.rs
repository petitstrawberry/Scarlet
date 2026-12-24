//! Architecture-specific code for Scarlet kernel
//!
//! This module contains architecture-specific implementations and definitions
//! for the Scarlet kernel. Each architecture has its own set of files that
//! implement the necessary functionality.
//!

/// Policy for whether user-mode should run with IRQs enabled immediately after
/// returning from the kernel (e.g. `sret`/`eret`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserReturnIrqPolicy {
    /// Do not change the interrupt state; honor the trapframe/arch default.
    Inherit,
    /// Ensure IRQs are enabled right after returning to user mode.
    Enable,
    /// Ensure IRQs are disabled right after returning to user mode.
    Disable,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    User,
    Kernel,
    GuestUser,
    GuestKernel,
}

/// Options applied right before returning to user mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserEntryOptions {
    pub irq_policy: UserReturnIrqPolicy,
}

impl Default for UserEntryOptions {
    fn default() -> Self {
        Self {
            irq_policy: UserReturnIrqPolicy::Inherit,
        }
    }
}

pub mod cpu_features;
#[cfg(not(feature = "hosted"))]
pub(crate) mod task_context;
#[cfg(feature = "hosted")]
#[path = "../hosted/task_context.rs"]
pub(crate) mod task_context;
pub mod user_context;

/// Report the BSP's features after the user register-context policy is set.
pub(crate) fn report_boot_cpu_features(cpu_id: usize) {
    #[cfg(target_arch = "aarch64")]
    aarch64::cpu_features::register_boot_cpu(cpu_id);
    #[cfg(not(target_arch = "aarch64"))]
    let _ = cpu_id;
}

/// Freeze the userspace feature contract before the first ELF is loaded.
pub(crate) fn publish_user_cpu_features(cpu_count: usize) {
    #[cfg(target_arch = "aarch64")]
    aarch64::cpu_features::publish(cpu_count);
    #[cfg(not(target_arch = "aarch64"))]
    let _ = cpu_count;
}

/// ELF capability words, when this architecture has a published ABI for them.
pub(crate) fn user_cpu_capabilities() -> Option<cpu_features::CpuCapabilities> {
    #[cfg(target_arch = "aarch64")]
    {
        Some(aarch64::cpu_features::userspace_capabilities())
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        None
    }
}

pub use user_context::{
    init_from_fdt as init_user_context_from_fdt, user_fpu_enabled, user_vector_enabled,
};

#[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
pub mod riscv;
#[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
pub use riscv::*;
// Preserve the existing RV64 BSP module path while implementation code shares
// the ISA module. RV32 never exposes an architecture named riscv64.
#[cfg(target_arch = "riscv64")]
pub use riscv as riscv64;

#[cfg(target_arch = "aarch64")]
pub mod aarch64;
#[cfg(target_arch = "aarch64")]
pub use aarch64::*;

#[cfg(target_arch = "x86_64")]
pub mod x86_64;
#[cfg(target_arch = "x86_64")]
pub use x86_64::*;
