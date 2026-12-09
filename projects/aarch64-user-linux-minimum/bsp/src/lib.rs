//! Device adapters for the AArch64 Linux hosted BSP.

#[cfg(not(all(target_arch = "aarch64", target_os = "linux", target_env = "gnu")))]
compile_error!("This BSP requires AArch64 Linux with a GNU userspace");

pub use scarlet_hosted_devices::{block, root_image, terminal};
