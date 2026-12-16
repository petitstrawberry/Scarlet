//! An HTTP server linked with the Scarlet kernel on the QEMU `virt` machine.
//!
//! QEMU loads the image as a Linux arm64 Image and the kernel's Linux boot
//! entry (`_head`) starts it. This BSP sets up the board's interrupt and timer
//! controllers, names the device drivers the image contains and enters the C
//! program, which calls the kernel's Linux entries by name.

#![no_std]
#![no_main]

extern crate alloc;
extern crate scarlet_modules;

use alloc::boxed::Box;

use scarlet_modules::scarlet;

/// QEMU `virt` GICv3 (`gic-version=3`) distributor, and the redistributor of
/// the boot CPU, the only one that runs. Both TCG and hardware virtualization
/// provide this version; HVF has no GICv2.
const GICD_BASE: u64 = 0x0800_0000;
const GICD_SIZE: usize = 0x1_0000;
const GICR_BASE: u64 = 0x080a_0000;
const GICR_SIZE: usize = 0x2_0000;
const GIC_CPUS: u32 = 1;
/// Highest interrupt ID on the board: 32 SGIs and PPIs, then 256 SPIs.
const GIC_MAX_INTERRUPT: u32 = 287;

unsafe extern "C" {
    fn scarlet_unikernel_start_c() -> !;
}

/// Register and initialize the board's controllers: the generic timer and the
/// GICv3. Called once the heap is ready, before any interrupt is enabled.
#[unsafe(no_mangle)]
extern "C" fn scarlet_unikernel_platform_init() {
    use scarlet::arch::aarch64::interrupt::{TimerInterruptRoute, configure_timer_interrupt_route};
    use scarlet::drivers::pic::arm_generic_timer::{ArmGenericTimer, timer_ppi_irq};
    use scarlet::drivers::pic::gicv3::GicV3;
    use scarlet::environment::MAX_NUM_CPUS;
    use scarlet::interrupt::{CpuId, InterruptManager};

    scarlet_modules::force_link();
    InterruptManager::global()
        .register_timer_controller_for_range(
            Box::new(ArmGenericTimer::new()),
            0..MAX_NUM_CPUS as CpuId,
        )
        .expect("register generic timer");
    let distributor = scarlet::vm::ioremap(GICD_BASE, GICD_SIZE).expect("map GIC distributor");
    let redistributor = scarlet::vm::ioremap(GICR_BASE, GICR_SIZE).expect("map GIC redistributor");
    InterruptManager::global()
        .register_external_controller(Box::new(GicV3::new(
            distributor,
            redistributor,
            GIC_MAX_INTERRUPT,
            GIC_CPUS,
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

    // The drivers of this image: the network, entropy and block devices on
    // the virtio-mmio transports, and the clock that holds the date.
    use scarlet::drivers::virtio::device::{
        VIRTIO_MMIO_BLOCK, VIRTIO_MMIO_NET, VIRTIO_MMIO_RNG, register_mmio_driver_with,
    };
    register_mmio_driver_with(&[VIRTIO_MMIO_BLOCK, VIRTIO_MMIO_NET, VIRTIO_MMIO_RNG]);
    scarlet::drivers::rtc::pl031::register_pl031_rtc();
    scarlet::unikernel::probe_devices();

    // The disk is an ext2 file system the server reads and keeps its log on.
    use scarlet::fs::vfs_v2::drivers::ext2::Ext2Driver;
    match scarlet::unikernel::mount_block_device(&Ext2Driver, 0, "/www/disk") {
        Ok(()) => scarlet::println!("[httpd] mounted the disk at /www/disk"),
        Err(error) => scarlet::println!("[httpd] no disk: {}", error.message),
    }
}

#[unsafe(no_mangle)]
extern "C" fn scarlet_unikernel_main() -> ! {
    // SAFETY: The C runtime is linked into this image and entered once.
    unsafe { scarlet_unikernel_start_c() }
}
