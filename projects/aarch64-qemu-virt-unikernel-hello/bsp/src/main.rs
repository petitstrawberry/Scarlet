//! A C program linked with the Scarlet kernel on the QEMU `virt` machine.
//!
//! QEMU loads the image as a Linux arm64 Image and the kernel's Linux boot
//! entry (`_head`) starts it. This BSP sets up the board's interrupt and timer
//! controllers and enters the C program, which calls the kernel's Linux
//! entries by name.

#![no_std]
#![no_main]

extern crate alloc;
extern crate scarlet_modules;

use alloc::boxed::Box;

use scarlet_modules::scarlet;

/// QEMU `virt` GICv2 (`gic-version=2`) distributor and CPU interface.
const GICD_BASE: u64 = 0x0800_0000;
const GICC_BASE: u64 = 0x0801_0000;
const GIC_WINDOW: usize = 0x1_0000;
/// Interrupt lines the GIC driver manages: SGIs, PPIs and the SPIs in use.
const GIC_LINES: u32 = 256;

unsafe extern "C" {
    fn scarlet_unikernel_start_musl() -> !;
}

/// Register and initialize the board's controllers: the generic timer and the
/// GICv2. Called once the heap is ready, before any interrupt is enabled.
#[unsafe(no_mangle)]
extern "C" fn scarlet_unikernel_platform_init() {
    use scarlet::arch::aarch64::interrupt::{TimerInterruptRoute, configure_timer_interrupt_route};
    use scarlet::drivers::pic::arm_generic_timer::{ArmGenericTimer, timer_ppi_irq};
    use scarlet::drivers::pic::gic::Gic;
    use scarlet::environment::MAX_NUM_CPUS;
    use scarlet::interrupt::{CpuId, InterruptManager};

    scarlet_modules::force_link();
    InterruptManager::global()
        .register_timer_controller_for_range(
            Box::new(ArmGenericTimer::new()),
            0..MAX_NUM_CPUS as CpuId,
        )
        .expect("register generic timer");
    let distributor = scarlet::vm::ioremap(GICD_BASE, GIC_WINDOW).expect("map GIC distributor");
    let cpu_interface = scarlet::vm::ioremap(GICC_BASE, GIC_WINDOW).expect("map GIC CPU interface");
    InterruptManager::global()
        .register_external_controller(Box::new(Gic::new(
            distributor,
            cpu_interface,
            GIC_LINES,
            MAX_NUM_CPUS as u32,
        )))
        .expect("register GIC");
    // The timer interrupt arrives as a GIC private peripheral interrupt.
    configure_timer_interrupt_route(
        TimerInterruptRoute::ExternalControllerIrq,
        Some(timer_ppi_irq()),
    );
    // The kernel's order: the external controller, then the boot CPU's view.
    InterruptManager::global().init_controllers();
    InterruptManager::global().init_controllers_for_cpu(0);
}

#[unsafe(no_mangle)]
extern "C" fn scarlet_unikernel_main() -> ! {
    // SAFETY: The C runtime is linked into this image and entered once.
    unsafe { scarlet_unikernel_start_musl() }
}
