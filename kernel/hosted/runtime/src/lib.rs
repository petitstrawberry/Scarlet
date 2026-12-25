//! Native execution and memory primitives for the user-mode kernel.

#[cfg(not(all(
    target_arch = "aarch64",
    any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "scarlet"
    )
)))]
compile_error!("The hosted runtime supports AArch64 Linux, macOS, iOS, and Scarlet");

pub mod context;
pub mod cpu_binding;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod exclusive;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod fetched_instruction;
#[cfg(target_os = "macos")]
pub mod hvf;
#[cfg(target_os = "ios")]
pub mod in_process;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod platform_register;
mod platform_vm;
pub use platform_vm::synchronize_instructions;
pub mod ram;
pub mod run_gate;
#[cfg(target_os = "scarlet")]
pub mod scarlet;
#[cfg(target_os = "ios")]
pub mod signed_image;
pub mod smp;
#[cfg(target_os = "macos")]
pub mod trampoline;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod worker;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod worker_channel;
#[cfg(not(target_os = "scarlet"))]
pub mod worker_context;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod worker_memory;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod worker_thread;
