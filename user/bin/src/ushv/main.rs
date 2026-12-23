//! U-SHV, the native userspace virtual machine monitor of Scarlet.
//!
//! The kernel part of Scarlet's Type-2 hypervisor (SHV) runs the vCPUs, their
//! timers, the firmware interface that starts and stops them (PSCI or SBI) and,
//! on AArch64, the interrupt controller. U-SHV gives the guest its memory and
//! devices, and loads what it boots.
//!
//! The machine has a 16550 UART, and VIRTIO devices behind the MMIO transport:
//! disks, network devices, an entropy source, and a console if asked for. A
//! device tree describes it to the guest. See [`USAGE`] for the options, and [`image`] for the guests
//! that it boots.

#![no_std]
#![no_main]

#[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
extern crate alloc;
extern crate scarlet_std;

#[cfg(target_arch = "aarch64")]
#[path = "aarch64.rs"]
mod arch;
#[cfg(target_arch = "riscv64")]
#[path = "riscv64.rs"]
mod arch;

#[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
mod console;
#[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
mod device;
#[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
mod devices;
#[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
mod dtb;
#[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
mod image;
#[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
mod machine;
#[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
mod memory;
#[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
mod options;

#[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
#[unsafe(no_mangle)]
fn main() -> i32 {
    use options::{Options, USAGE};
    use scarlet_std::println;

    let arguments = scarlet_std::env::args_vec();
    let options = match Options::parse(arguments.get(1..).unwrap_or_default()) {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!("{}", USAGE);
            return 0;
        }
        Err(error) => {
            println!("ushv: {}\n\n{}", error, USAGE);
            return 2;
        }
    };
    match machine::run(&options) {
        Ok(code) => code,
        Err(error) => {
            println!("ushv: {}", error);
            1
        }
    }
}

#[cfg(not(any(target_arch = "riscv64", target_arch = "aarch64")))]
#[unsafe(no_mangle)]
fn main() -> i32 {
    scarlet_std::println!("ushv: hardware virtualization is unavailable on this architecture");
    127
}
