//! A C program linked with the Scarlet kernel on the QEMU `virt` machine.
//!
//! The kernel's Linux boot entry (`_sbi_start`) starts the image. This BSP
//! sets up the board's interrupt and timer controllers and enters the C
//! program, which calls the kernel's Linux entries by name.

#![no_std]
#![no_main]

extern crate alloc;
extern crate scarlet_modules;

use alloc::boxed::Box;
use alloc::vec;

use scarlet_modules::scarlet;

/// QEMU `virt` PLIC physical base and window size.
const PLIC_BASE: u64 = 0x0c00_0000;
const PLIC_SIZE: usize = 0x40_0000;
/// QEMU `virt` PLIC source count (FDT `riscv,ndev`).
const PLIC_SOURCES: u32 = 95;
/// QEMU `virt` timebase frequency.
const TIMEBASE_HZ: u64 = 10_000_000;

unsafe extern "C" {
    fn scarlet_unikernel_start_musl() -> !;
}

/// Register and initialize the board's controllers: SBI timer and software
/// interrupts, and the PLIC. Called once the heap is ready, before any
/// interrupt is enabled.
#[unsafe(no_mangle)]
extern "C" fn scarlet_unikernel_platform_init() {
    use scarlet::drivers::pic::plic::Plic;
    use scarlet::drivers::pic::sbi_ipi::SbiIpi;
    use scarlet::drivers::pic::sbi_timer::SbiTimer;
    use scarlet::environment::MAX_NUM_CPUS;
    use scarlet::interrupt::{CpuId, InterruptManager};

    scarlet_modules::force_link();
    let cpus = 0..MAX_NUM_CPUS as CpuId;
    // OpenSBI's PMP reserves the CLINT for M-mode, so timer and software
    // interrupts go through SBI TIME and IPI.
    InterruptManager::global()
        .register_timer_controller_for_range(
            Box::new(SbiTimer::new(MAX_NUM_CPUS, TIMEBASE_HZ)),
            cpus.clone(),
        )
        .expect("register SBI timer");
    InterruptManager::global()
        .register_software_interrupt_controller_for_range(Box::new(SbiIpi::new(MAX_NUM_CPUS)), cpus)
        .expect("register SBI IPI");
    let plic = scarlet::vm::ioremap(PLIC_BASE, PLIC_SIZE).expect("map PLIC");
    InterruptManager::global()
        .register_external_controller(Box::new(Plic::with_contexts(
            plic,
            PLIC_SOURCES,
            vec![1], // hart 0, S-mode context
        )))
        .expect("register PLIC");
    // The kernel's order: the external controller, then the boot CPU's view.
    InterruptManager::global().init_controllers();
    InterruptManager::global().init_controllers_for_cpu(0);
}

#[unsafe(no_mangle)]
extern "C" fn scarlet_unikernel_main() -> ! {
    // SAFETY: The C runtime is linked into this image and entered once.
    unsafe { scarlet_unikernel_start_musl() }
}
