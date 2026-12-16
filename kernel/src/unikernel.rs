//! Minimal unikernel-mode entry and application API skeleton.
//!
//! Enabled by the `unikernel` Cargo feature (off by default). In this mode the
//! kernel reuses only the bare-metal memory preparation performed by
//! [`crate::start_kernel`] (PMM, kernel page table, direct map, heap, FDT, and
//! early console) and runs the statically linked application entry
//! [`scarlet_unikernel_main`] on one CPU, in one address space, with kernel
//! privilege, calling syscall handlers directly instead of trapping. Initcalls
//! do not run: what an image contains is what its application and BSP name.
//!
//! # Components
//!
//! A component is a kernel feature. `cargo scarlet` turns one on when the
//! image links the call that needs it, so a project does not list them.
//!
//! - `unikernel-fs`: a root file system in memory ([`fs`]), and the calls
//!   that take a path.
//! - `unikernel-network`: the network stack and the socket calls. The address
//!   comes from the boot command line (`ip=`, `mask=`, `gw=`).
//! - `unikernel-terminal`: terminals.
//!
//! Devices are not a component. The BSP registers the drivers it wants by
//! name and calls [`probe_devices`], so the image links those drivers only.
//!
//! The scheduler is a component too (`unikernel-scheduler`):
//!
//! - Without it the application is the only execution context. It runs with
//!   interrupts masked. A call that waits stops the CPU
//!   until an interrupt is pending and services it, so interrupt handling is
//!   linked only into an image that waits.
//! - With it the timer and scheduler start, and the application runs as a
//!   kernel task. Blocking calls switch to other tasks like any kernel task
//!   does; a kernel task is not preempted while it computes.
//!
//! # Platform
//!
//! The BSP defines `scarlet_unikernel_platform_init`, which registers and
//! initializes the interrupt and timer controllers before the application
//! (and, with the scheduler, before the scheduler) starts.
//!
//! # Application stack
//!
//! The application's initial thread runs on a stack of its own, not on the
//! boot stack or a task's kernel stack, which are sized for the kernel. The
//! BSP's linker script reserves it between `__APPLICATION_STACK_START` and
//! `__APPLICATION_STACK_END`, so each image chooses the size its program
//! needs. The kernel's handlers run on it too, so it is at least as large as a
//! task's kernel stack. Nothing guards it.
//!
//! # Application entry
//!
//! A linked unikernel application or BSP defines the entry symbol:
//!
//! ```ignore
//! #[unsafe(no_mangle)]
//! pub extern "C" fn scarlet_unikernel_main() -> ! {
//!     let ctx = scarlet::unikernel::context();
//!     scarlet::println!("unikernel app on cpu={}", ctx.cpu_id);
//!     scarlet::unikernel::console_write_str("direct console call\n");
//!     scarlet::unikernel::halt_forever()
//! }
//! ```

use core::fmt;

use alloc::string::ToString;

use crate::{BootInfo, DeviceSource};
use crate::environment::{TASK_KERNEL_STACK_SIZE, USER_LOWER_CANONICAL_END};
use crate::object::capability::memory_mapping::{AccessKind, AccessOp};
use crate::sync::Once;
use crate::task::new_kernel_task;
use crate::vm::vmem::PhysicalMemoryArea;

/// Type of a statically linked unikernel application entry point.
pub type AppEntry = extern "C" fn() -> !;

unsafe extern "C" {
    /// Application entry point supplied by the linked unikernel app/BSP.
    pub fn scarlet_unikernel_main() -> !;
    /// Interrupt and timer controller setup supplied by the BSP.
    fn scarlet_unikernel_platform_init();
    /// Bounds of the application stack, from the BSP's linker script.
    static __APPLICATION_STACK_START: u8;
    static __APPLICATION_STACK_END: u8;
}

/// Immutable boot context published before the application entry runs.
#[derive(Clone, Copy, Debug)]
pub struct UnikernelContext {
    /// Logical boot CPU ID.
    pub cpu_id: usize,
    /// Number of CPUs reported by the boot protocol (the baseline uses only the boot CPU).
    pub cpu_count: usize,
    /// Boot command line, or an empty string when absent.
    pub cmdline: &'static str,
    /// Physical start address of the fixed kernel heap reserved during boot.
    pub heap_start: u64,
    /// Size in bytes of the fixed kernel heap reserved during boot.
    pub heap_size: usize,
    /// Where the boot protocol describes the board's devices.
    pub device_source: DeviceSource,
}

/// The file system component.
#[cfg(feature = "unikernel-fs")]
pub mod fs;

#[cfg(feature = "network")]
mod dhcp;

/// Find the board's devices and give each to a driver registered for it.
///
/// The BSP calls this from `scarlet_unikernel_platform_init`, after it has
/// initialized the interrupt controllers and registered its drivers, for
/// example with
/// [`register_mmio_driver_with`](crate::drivers::virtio::device::register_mmio_driver_with).
/// A device no registered driver matches is left alone.
pub fn probe_devices() {
    crate::device::manager::DeviceManager::get_manager()
        .populate_devices_from_source(&context().device_source, None);
}

/// Mount the file system on a block device at `target`.
///
/// The BSP calls this after [`probe_devices`], naming the driver so that only
/// that file system is linked, for example
/// [`Ext2Driver`](crate::fs::vfs_v2::drivers::ext2::Ext2Driver). `index`
/// counts the block devices in the order they were found. `target` is created
/// if it does not exist.
///
/// Fails without the file component (`unikernel-fs`), which a project whose
/// BSP mounts a device names in its `scarlet.toml`.
pub fn mount_block_device(
    driver: &dyn crate::fs::FileSystemDriver,
    index: usize,
    target: &str,
) -> Result<(), crate::fs::FileSystemError> {
    #[cfg(feature = "unikernel-fs")]
    return fs::mount_block_device(driver, index, target);
    #[cfg(not(feature = "unikernel-fs"))]
    {
        let _ = (driver, index, target);
        Err(crate::fs::FileSystemError::new(
            crate::fs::FileSystemErrorKind::NotSupported,
            "the file component is off",
        ))
    }
}

/// The boot command line as a C string, for the application's start code.
///
/// Copies at most `size - 1` bytes to `buffer`, ends them with a zero byte and
/// returns the length of the whole command line.
///
/// # Safety
///
/// `buffer` must be valid for writes of `size` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn scarlet_unikernel_cmdline(buffer: *mut u8, size: usize) -> usize {
    let cmdline = context().cmdline.as_bytes();
    if size > 0 {
        let length = cmdline.len().min(size - 1);
        // SAFETY: The caller provides `size` writable bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(cmdline.as_ptr(), buffer, length);
            buffer.add(length).write(0);
        }
    }
    cmdline.len()
}

static CONTEXT: Once<UnikernelContext> = Once::new();

/// Return the boot context published by [`unikernel_entry`].
pub fn context() -> &'static UnikernelContext {
    CONTEXT.get().expect("unikernel context is not initialized")
}

/// Enter unikernel mode after shared bare-metal memory preparation.
///
/// Called by [`crate::start_kernel`] when the `unikernel` feature is enabled.
/// It publishes the boot context, lets the BSP set up its controllers, and
/// schedules the linked application. It does not run initcalls, initialize the
/// device framework, mount a VFS, or load `/init`.
pub fn unikernel_entry(boot_info: &BootInfo, heap_paddr: PhysicalMemoryArea) -> ! {
    let cpu_id = boot_info.cpu_id;
    let _ = CONTEXT.set(UnikernelContext {
        cpu_id,
        cpu_count: boot_info.cpu_count,
        cmdline: boot_info.cmdline.unwrap_or(""),
        heap_start: heap_paddr.start,
        heap_size: heap_paddr.size(),
        device_source: boot_info.device_source,
    });

    let mut application = new_kernel_task("unikernel".to_string(), 0, application_entry);
    application.init_linked_application();
    #[cfg(feature = "abi-linux")]
    crate::abi::linux::generic::direct::init(&application);
    #[cfg(feature = "unikernel-fs")]
    fs::init(&application, boot_info.get_initramfs_vaddr());
    // The protocol layers exist before a driver registers an interface.
    #[cfg(feature = "network")]
    {
        crate::network::NetworkManager::init();
        application.set_network(crate::network::NetworkManager::root().clone());
    }

    // SAFETY: Unikernel mode requires the linked BSP to provide this symbol.
    // The kernel heap and page table are ready and interrupts are disabled.
    unsafe { scarlet_unikernel_platform_init() };
    #[cfg(feature = "network")]
    crate::network::config::apply_cmdline_config(context().cmdline);
    run(application, cpu_id)
}

/// Schedule the application with an idle task and a timer tick.
#[cfg(scheduler)]
fn run(application: crate::task::Task, cpu_id: usize) -> ! {
    use crate::sched::scheduler::{
        enqueue_task, register_online_cpu, register_task, spawn_idle_task, start_scheduler,
    };

    // Registered first, so the application is PID 1.
    let application = register_task(application);
    APPLICATION_TASK.call_once(|| application);
    crate::interrupt::enable_cpu_interrupts();
    crate::timer::get_kernel_timer().init(cpu_id);
    enqueue_task(application, cpu_id);
    register_online_cpu(cpu_id);
    spawn_idle_task(cpu_id);
    crate::enter_first_task(start_scheduler())
}

/// The linked application's initial task, whose ID names its thread group. It
/// runs with kernel privilege, but it is the application: the process the ABI
/// layers show.
static APPLICATION_TASK: Once<usize> = Once::new();

/// Whether `thread_group_id` is the linked application's.
pub(crate) fn is_application_group(thread_group_id: usize) -> bool {
    APPLICATION_TASK.get() == Some(&thread_group_id)
}

/// Call the application as the only task.
#[cfg(not(scheduler))]
fn run(mut application: crate::task::Task, cpu_id: usize) -> ! {
    // The CPU the application runs on is the one online CPU.
    crate::sched::scheduler::mark_cpu_online(cpu_id);
    application
        .running_cpu
        .store(cpu_id, core::sync::atomic::Ordering::SeqCst);
    // What registering with the scheduler would assign.
    application.set_id(1);
    application.set_thread_group_id(1);
    application.set_namespace_id(1);
    APPLICATION_TASK.call_once(|| 1);
    crate::task::install_sole_task(application);
    // Interrupts are serviced by polling, never taken (`interrupt_polled`).
    assert!(
        !crate::arch::interrupt::are_interrupts_enabled(),
        "interrupts enabled without the scheduler component"
    );
    application_entry();
    unreachable!("the linked application returned");
}

fn application_entry() {
    crate::println!("[unikernel] entering linked application");
    // The boot stack and a task's kernel stack are sized for the kernel. The
    // application runs on the stack its image reserves.
    let start = core::ptr::addr_of!(__APPLICATION_STACK_START) as usize;
    let top = core::ptr::addr_of!(__APPLICATION_STACK_END) as usize;
    assert!(
        top % 16 == 0 && top.saturating_sub(start) >= TASK_KERNEL_STACK_SIZE,
        "the application stack must be 16-byte aligned and hold a kernel stack"
    );
    // SAFETY: The image reserves this range for the stack and nothing else
    // uses it, and `on_application_stack` does not return.
    unsafe { crate::arch::app_thread::leave(0, 0, top, on_application_stack) }
}

extern "C" fn on_application_stack(_: usize, _: usize) -> ! {
    // `ip=dhcp` on the command line: the application task can wait for the
    // replies, which nothing before it can.
    #[cfg(feature = "network")]
    if context()
        .cmdline
        .split_whitespace()
        .any(|word| word == "ip=dhcp" || word == "net.ip=dhcp")
    {
        let interrupts = crate::arch::interrupt::save_and_disable_interrupts();
        dhcp::configure(crate::network::NetworkManager::root());
        crate::arch::interrupt::restore_interrupts(interrupts);
    }
    // SAFETY: Unikernel mode requires the linked app/BSP to provide this
    // symbol.
    unsafe { scarlet_unikernel_main() }
}

/// Map the page an application access faulted on.
///
/// The application has no separate address space, so its demand faults reach
/// the kernel trap handler. Returns `false` when the address is not covered by
/// an application mapping that permits `op`.
pub(crate) fn resolve_application_fault(vaddr: usize, op: AccessOp) -> bool {
    let Some(task) = crate::task::mytask() else {
        return false;
    };
    if !task.uses_direct_kernel_buffers() || vaddr >= USER_LOWER_CANONICAL_END {
        return false;
    }
    task.vm_manager.search_memory_map(vaddr).is_some()
        && task
            .vm_manager
            .lazy_map_page_with(AccessKind {
                op,
                vaddr,
                size: None,
            })
            .is_ok()
}

/// Linux-compatible direct-call surface for linked unikernel applications.
///
/// Unlike [`console_write_str`], these functions go through the Linux ABI
/// syscall handlers and the Linux descriptor/handle tables. Standard descriptors
/// 0, 1, and 2 are pre-opened to the early console; fd 0 has no input backend.
#[cfg(feature = "abi-linux")]
pub mod linux {
    use crate::abi::linux::generic::direct;

    /// Compile-time Linux syscall entry for inlined stubs. The const number is
    /// folded to a direct typed handler call.
    #[inline(always)]
    pub fn syscall_const<const NUMBER: usize>(args: [usize; 6]) -> isize {
        direct::syscall_const::<NUMBER>(args)
    }

    /// Call the Linux `write(2)` handler on a kernel-address buffer.
    #[inline]
    pub fn write(fd: usize, buffer: &[u8]) -> isize {
        direct::write(fd, buffer.as_ptr() as usize, buffer.len())
    }

    /// Call the Linux `write(2)` handler on a raw kernel-address buffer.
    #[inline]
    pub fn write_raw(fd: usize, buffer: usize, count: usize) -> isize {
        direct::write(fd, buffer, count)
    }

    /// Call the Linux `read(2)` handler into a kernel-address buffer.
    #[inline]
    pub fn read(fd: usize, buffer: &mut [u8]) -> isize {
        direct::read(fd, buffer.as_mut_ptr() as usize, buffer.len())
    }

    /// Call the Linux `read(2)` handler on a raw kernel-address buffer.
    #[inline]
    pub fn read_raw(fd: usize, buffer: usize, count: usize) -> isize {
        direct::read(fd, buffer, count)
    }

    /// Call the Linux `clock_gettime(2)` handler with a 16-byte timespec
    /// output buffer in the shared address space.
    #[inline]
    pub fn clock_gettime(clock_id: i32, timespec: &mut [u8; 16]) -> isize {
        direct::clock_gettime(clock_id, timespec.as_mut_ptr() as usize)
    }

    /// Call the Linux `exit_group(2)` handler and stop the CPU.
    #[inline]
    pub fn exit_group(status: i32) -> ! {
        direct::exit_group(status)
    }

    /// Call the Linux `exit(2)` handler and stop the CPU.
    #[inline]
    pub fn exit(status: i32) -> ! {
        direct::exit(status)
    }
}

/// Direct C-ABI Linux syscall entries linked into the image.
#[cfg(feature = "abi-linux")]
pub use crate::abi::linux::generic::direct::{
    scarlet_unikernel_linux_clock_gettime, scarlet_unikernel_linux_exit,
    scarlet_unikernel_linux_exit_group, scarlet_unikernel_linux_read,
    scarlet_unikernel_linux_write,
};

/// Write formatted text through the early console.
///
/// This is a direct function call into the kernel early console; it does not
/// require the normal TTY/device console to be initialized.
pub fn console_print(args: fmt::Arguments<'_>) {
    crate::earlycon::print(args);
}

/// Write a string through the early console.
pub fn console_write_str(text: &str) {
    console_print(format_args!("{}", text));
}

/// Read monotonic time in nanoseconds from the architecture counter.
///
/// Returns 0 if the counter frequency is unavailable (for example on RISC-V
/// before FDT is available, though unikernel entry runs after FDT setup).
pub fn monotonic_time_ns() -> u64 {
    crate::arch::timer::read_time_ns()
}

/// Busy-wait for approximately `nanoseconds`.
///
/// This uses [`monotonic_time_ns`] and does not arm timer interrupts. If the
/// clock reads 0 (frequency unavailable, or no clock source), it returns
/// immediately instead of spinning forever.
pub fn delay_ns(nanoseconds: u64) {
    if nanoseconds == 0 {
        return;
    }
    let start = monotonic_time_ns();
    if start == 0 {
        return;
    }
    while monotonic_time_ns().wrapping_sub(start) < nanoseconds {
        if monotonic_time_ns() == 0 {
            return;
        }
        core::hint::spin_loop();
    }
}

/// Disable interrupts and park the boot CPU forever.
pub fn halt_forever() -> ! {
    crate::arch::interrupt::disable_interrupts();
    loop {
        core::hint::spin_loop();
    }
}
