//! RISC-V 64 QEMU `virt` unikernel BSP.
//!
//! The BSP owns boot entry, console-backend selection, and explicit driver
//! selection/initialization. The kernel provides only reusable driver
//! implementations and architecture primitives; it has no parallel unikernel
//! driver registry.

#![no_std]

extern crate alloc;

use core::arch::naked_asm;
use core::sync::atomic::{AtomicBool, Ordering};

use alloc::boxed::Box;
use alloc::vec;

pub use scarlet;

/// QEMU `virt` UART0 (NS16550-compatible) physical base.
pub const QEMU_VIRT_UART0: usize = 0x1000_0000;
/// QEMU `virt` PLIC physical base.
pub const QEMU_VIRT_PLIC: usize = 0x0c00_0000;
/// QEMU `virt` CLINT physical base.
pub const QEMU_VIRT_CLINT: usize = 0x0200_0000;
/// QEMU `virt` PLIC source count (FDT `riscv,ndev`).
pub const QEMU_VIRT_PLIC_NDEV: u32 = 95;
/// QEMU `virt` timebase frequency.
pub const QEMU_VIRT_TIMEBASE_HZ: u64 = 10_000_000;

#[repr(C, align(16))]
struct BootStack([u8; 64 * 1024]);

// Keep the initial stack in .data: it must survive BSS clearing and is only
// used until the kernel switches stacks as needed.
#[unsafe(link_section = ".data.boot_stack")]
static mut BOOT_STACK: BootStack = BootStack([0xa5; 64 * 1024]);

/// OpenSBI entry: install a temporary stack and hand the hart/FDT registers to
/// the BSP boot path unchanged.
#[unsafe(link_section = ".init")]
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub extern "C" fn arch_start_kernel(_hart_id: usize, _dtb_pa: usize) -> ! {
    naked_asm!(
        "la sp, {stack}",
        "li t0, {stack_size}",
        "add sp, sp, t0",
        "tail {entry}",
        stack = sym BOOT_STACK,
        stack_size = const 64 * 1024,
        entry = sym bsp_boot_entry,
    );
}

#[inline(never)]
extern "C" fn bsp_boot_entry(hart_id: usize, dtb_pa: usize) -> ! {
    scarlet::arch::riscv::boot::qemu_virt::qemu_virt_entry(
        hart_id,
        dtb_pa,
        platform_early_init,
    )
}

/// BSP early platform initialization, run after BSS clear and before the
/// first kernel print. Initializes the selected UART driver and points the
/// early console at it.
fn platform_early_init() {
    scarlet::drivers::uart::virt::init_static_ns16550(QEMU_VIRT_UART0);
    scarlet::arch::riscv::earlycon::select_ns16550(QEMU_VIRT_UART0);
}

static PLATFORM_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// Initialize the minimal required QEMU `virt` platform driver set:
/// UART0 (already initialized for early console), CLINT (timer + software
/// interrupts), and PLIC (external interrupt controller).
///
/// Call from the application entry after the kernel heap is ready.
pub fn init_platform() {
    if PLATFORM_INITIALIZED.swap(true, Ordering::AcqRel) {
        return;
    }

    use scarlet::drivers::pic::plic::Plic;
    use scarlet::drivers::pic::sbi_ipi::SbiIpi;
    use scarlet::drivers::pic::sbi_timer::SbiTimer;
    use scarlet::environment::{MAX_NUM_CPUS, SCARLET_HHDM_BASE};
    use scarlet::interrupt::{CpuId, InterruptManager};

    let max_cpus = MAX_NUM_CPUS as CpuId;

    // QEMU virt's CLINT/ACLINT is M-mode firmware owned (OpenSBI PMP blocks
    // S-mode access), so timer and software interrupts use SBI TIME/IPI.
    let timer = Box::new(SbiTimer::new(
        MAX_NUM_CPUS,
        QEMU_VIRT_TIMEBASE_HZ,
    ));
    InterruptManager::global()
        .register_timer_controller_for_range(timer, 0..max_cpus)
        .expect("register SBI timer controller");

    let software = Box::new(SbiIpi::new(MAX_NUM_CPUS));
    InterruptManager::global()
        .register_software_interrupt_controller_for_range(software, 0..max_cpus)
        .expect("register SBI software interrupt controller");

    // PLIC is directly accessible from S-mode and handles external devices.
    let plic = Box::new(Plic::with_contexts(
        SCARLET_HHDM_BASE + QEMU_VIRT_PLIC,
        QEMU_VIRT_PLIC_NDEV,
        vec![1], // hart 0 S-mode context
    ));
    InterruptManager::global()
        .register_external_controller(plic)
        .expect("register PLIC external interrupt controller");

    // Actually run the cold-boot initialization of the SBI timer/IPI and PLIC
    // (priorities/enables/threshold) for CPU 0.
    InterruptManager::global().init_controllers_for_cpu(0);

    scarlet::println!(
        "[bsp] QEMU virt platform ready: uart0={:#x} sbi-timer=10MHz sbi-ipi plic={:#x}",
        QEMU_VIRT_UART0,
        QEMU_VIRT_PLIC
    );
}
