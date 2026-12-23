//! The devices of the machine.

#[cfg(target_arch = "riscv64")]
pub mod plic;
pub mod uart;
pub mod virtio;
