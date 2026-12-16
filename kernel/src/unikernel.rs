//! Minimal unikernel-mode entry and application API skeleton.
//!
//! Enabled by the `unikernel` Cargo feature (off by default). In this mode the
//! kernel reuses only the bare-metal memory preparation performed by
//! [`crate::start_kernel`] (PMM, boot page table, direct map, heap, FDT, and
//! early console), then calls the statically linked application entry
//! [`scarlet_unikernel_main`].
//!
//! The baseline assumes one CPU, one address space, kernel privilege, and
//! direct Rust function calls. Tasks, scheduler, syscalls, ABIs, VFS, network,
//! Shield, device discovery, and initcalls are not started.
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
//!
//! # Direct-linked native syscall backend (legacy/comparison slice)
//!
//! The main unikernel target is the Linux-compatible ABI surface in
//! [`linux`] (and `abi::linux::generic::direct`). The native functions below
//! are a smaller comparison slice for the legacy `scarlet-std` /
//! `scarlet-sys` raw facade: a native application could call
//! [`scarlet_unikernel_syscall`] and [`scarlet_unikernel_syscall_u64`] as
//! ordinary linked functions instead of executing `ecall`/`svc`. That legacy
//! facade is not modified or given a new unikernel target by this work; whether
//! to support it later is an open decision. The existing native slice covers:
//!
//! - console: `StreamWrite` for handles 1 and 2, and `Putchar`
//! - time: `MonotonicTime`, `SystemTime` (wall clock if initialized), and
//!   busy-wait `Sleep`
//! - exit/halt: `Exit`, `ExitGroup`, and firmware-backed `Shutdown`
//! - allocator: `Sbrk` (fresh kernel-heap-backed spans for `scarlet-rt`)
//! - single-app identity: `Getpid`/`Getppid`, no-op `Yield`
//!
//! Every other native syscall returns the legacy generic failure sentinel
//! (`usize::MAX`), except stream reads and the explicit `-errno` status
//! operations, which return `-ENOSYS`. No task, handle table, VFS, network,
//! socket, or IPC state exists in this mode.

use core::alloc::Layout;
use core::fmt;

use scarlet_abi::Syscall;

use crate::environment::PAGE_SIZE;
use crate::sync::Once;
use crate::vm::vmem::PhysicalMemoryArea;
use crate::BootInfo;

/// Type of a statically linked unikernel application entry point.
pub type AppEntry = extern "C" fn() -> !;

unsafe extern "C" {
    /// Application entry point supplied by the linked unikernel app/BSP.
    pub fn scarlet_unikernel_main() -> !;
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
}

static CONTEXT: Once<UnikernelContext> = Once::new();

/// Return the boot context published by [`unikernel_entry`].
pub fn context() -> &'static UnikernelContext {
    CONTEXT
        .get()
        .expect("unikernel context is not initialized")
}

/// Enter unikernel mode after shared bare-metal memory preparation.
///
/// Called by [`crate::start_kernel`] when the `unikernel` feature is enabled.
/// It publishes the boot context and transfers control directly to the linked
/// application entry `scarlet_unikernel_main`. It does not run initcalls,
/// initialize the device framework or interrupt controller, mount a VFS, load
/// `/init`, or start the scheduler.
pub fn unikernel_entry(boot_info: &BootInfo, heap_paddr: PhysicalMemoryArea) -> ! {
    let heap_size = heap_paddr.size();
    let _ = CONTEXT.set(UnikernelContext {
        cpu_id: boot_info.cpu_id,
        cpu_count: boot_info.cpu_count,
        cmdline: boot_info.cmdline.unwrap_or(""),
        heap_start: heap_paddr.start,
        heap_size,
    });

    // Driver selection is owned by the BSP/project. Normal initcall sections
    // stay absent in unikernel builds; the BSP calls the selected driver
    // initialization functions directly before/around this entry.

    #[cfg(feature = "abi-linux")]
    crate::abi::linux::generic::direct::init();

    crate::println!(
        "[unikernel] entering direct application entry on CPU {} (heap {:#x} + {:#x})",
        boot_info.cpu_id,
        heap_paddr.start,
        heap_size
    );

    // SAFETY: Unikernel mode requires the linked app/BSP to provide this
    // symbol. The boot CPU is in kernel mode with the fixed heap and boot page
    // table ready; the entry never returns.
    unsafe { scarlet_unikernel_main() }
}

/// Linux-compatible direct-call surface for linked unikernel applications.
///
/// Unlike [`console_write_str`], these functions go through the Linux ABI
/// syscall handlers and the Linux descriptor/handle tables. Standard descriptors
/// 0, 1, and 2 are pre-opened to the early console; fd 0 has no input backend.
#[cfg(feature = "abi-linux")]
pub mod linux {
    use super::*;
    use crate::abi::linux::generic::direct;

    /// Invoke a Linux syscall number with six arguments. Unsupported syscalls
    /// return `-ENOSYS`. Prefer the typed functions or [`syscall_const`] in
    /// inlined stubs when the number is known at compile time.
    #[inline]
    pub fn syscall(number: usize, args: [usize; 6]) -> isize {
        direct::syscall(number, args)
    }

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
    scarlet_unikernel_linux_syscall, scarlet_unikernel_linux_write,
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

// ---------------------------------------------------------------------------
// Direct-linked syscall backend
// ---------------------------------------------------------------------------

/// Legacy native generic failure sentinel (`SYSCALL_ERROR`, historically -1).
const DIRECT_ERROR: usize = usize::MAX;
/// Explicit ENOSYS for consumers whose ABI decodes a negative errno.
const DIRECT_ENOSYS: usize = (-(38isize)) as usize;

fn console_write(ptr: usize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    if ptr == 0 {
        return DIRECT_ERROR;
    }
    // SAFETY: The direct-linked ABI caller supplies a readable buffer of
    // `len` bytes. In unikernel mode the application runs in the kernel address
    // space and there is no user/kernel copy boundary.
    let data = unsafe { core::slice::from_raw_parts(ptr as *const u8, len) };
    crate::earlycon::write_bytes(data);
    len
}

fn system_time_ns() -> u64 {
    let Some((unix_ns, anchor_monotonic_ns)) = crate::time::wall_clock_anchor() else {
        return u64::MAX;
    };
    let now_ns = monotonic_time_ns();
    unix_ns
        .saturating_add(now_ns.saturating_sub(anchor_monotonic_ns))
        .min(u64::MAX - 1)
}

fn sbrk(increment: usize) -> usize {
    let increment = increment as isize;
    if increment <= 0 {
        return DIRECT_ERROR;
    }
    let size = increment as usize;
    let Ok(layout) = Layout::from_size_align(size, PAGE_SIZE) else {
        return DIRECT_ERROR;
    };
    // SAFETY: `layout` is nonzero-sized and page-aligned. The allocation is
    // intentionally leaked: the application's legacy talc allocator owns this
    // span as an independent heap and never returns it to the kernel.
    let ptr = unsafe { alloc::alloc::alloc(layout) };
    if ptr.is_null() {
        return DIRECT_ERROR;
    }
    ptr as usize
}

fn sleep_nanos(args: &[usize; 6]) -> u64 {
    let mut words = [0usize; scarlet_abi::native_scalar::U64_WORDS];
    words.copy_from_slice(&args[..scarlet_abi::native_scalar::U64_WORDS]);
    scarlet_abi::native_scalar::u64_from_words(words)
}

fn errno_style_unsupported(number: usize) -> bool {
    let number = number;
    number == Syscall::StreamRead as usize
        || number == Syscall::StreamReadWithStatus as usize
        || number == Syscall::StreamWriteWithStatus as usize
        || number == Syscall::FileSetTimes as usize
        || number == Syscall::FileSync as usize
        || number == Syscall::FileSeekWithStatus as usize
        || number == Syscall::FileTruncateWithStatus as usize
        || number == Syscall::FileReadAtWithStatus as usize
        || number == Syscall::FileWriteAtWithStatus as usize
        || number == Syscall::FileLock as usize
        || number == Syscall::FileSetMode as usize
        || number == Syscall::HandleGetFlags as usize
        || number == Syscall::HandleSetFlags as usize
        || number == Syscall::HandleCloseWithStatus as usize
        || number == Syscall::HandleDuplicateWithStatus as usize
        || number == Syscall::HandleGetDescriptorFlags as usize
        || number == Syscall::HandleSetDescriptorFlags as usize
        || number == Syscall::VfsCanonicalize as usize
        || number == Syscall::VfsSetTimes as usize
        || number == Syscall::VfsMetadataWithStatus as usize
        || number == Syscall::VfsCreateDirectoryWithStatus as usize
        || number == Syscall::VfsOpenAt as usize
        || number == Syscall::VfsRemoveWithStatus as usize
        || number == Syscall::VfsRenameWithStatus as usize
}

fn direct_dispatch(number: usize, args: [usize; 6]) -> u64 {
    match number {
        n if n == Syscall::StreamWrite as usize => {
            let result = match args[0] {
                1 | 2 => console_write(args[1], args[2]),
                _ => DIRECT_ERROR,
            };
            result as u64
        }
        n if n == Syscall::Putchar as usize => {
            let result = match char::from_u32(args[0] as u32) {
                Some(ch) => console_write(&(ch as u8) as *const u8 as usize, 1),
                None => DIRECT_ERROR,
            };
            result as u64
        }
        n if n == Syscall::MonotonicTime as usize => monotonic_time_ns(),
        n if n == Syscall::SystemTime as usize => system_time_ns(),
        n if n == Syscall::Sleep as usize => {
            delay_ns(sleep_nanos(&args));
            0
        }
        n if n == Syscall::Exit as usize || n == Syscall::ExitGroup as usize => halt_forever(),
        n if n == Syscall::Shutdown as usize => {
            let action = match args[0] {
                0 | 2 => crate::system_power::Action::PowerOff,
                1 => crate::system_power::Action::Restart,
                _ => return DIRECT_ERROR as u64,
            };
            let _ = crate::arch::firmware_system_power(action);
            halt_forever()
        }
        n if n == Syscall::Sbrk as usize => sbrk(args[0]) as u64,
        n if n == Syscall::Getpid as usize => 1,
        n if n == Syscall::Getppid as usize => 0,
        n if n == Syscall::Yield as usize => 0,
        n if errno_style_unsupported(n) => DIRECT_ENOSYS as u64,
        _ => DIRECT_ERROR as u64,
    }
}

/// Direct-linked native syscall entry point for the `scarlet-sys` unikernel
/// backend.
///
/// This is a runtime-number fallback for the legacy `scarlet-std` /
/// `scarlet-sys` facade, not the main unikernel path. New applications should
/// use the typed Linux ABI entries (`unikernel::linux::{read, write,
/// clock_gettime, exit, exit_group}`) or per-function libc shim; this entry
/// keeps a runtime match over native syscall numbers.
///
/// # Safety
///
/// The caller must satisfy the selected operation's pointer, ownership, and
/// lifetime contract exactly as for the trap-based syscall ABI. The direct
/// call does not switch privilege, validate user address ranges, or advance a
/// trap frame.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn scarlet_unikernel_syscall(
    number: usize,
    arg0: usize,
    arg1: usize,
    arg2: usize,
    arg3: usize,
    arg4: usize,
    arg5: usize,
) -> usize {
    direct_dispatch(number, [arg0, arg1, arg2, arg3, arg4, arg5]) as usize
}

/// Direct-linked wide-result native syscall entry point.
///
/// Like [`scarlet_unikernel_syscall`], this is a number-format fallback for
/// the legacy native facade rather than the typed direct-call path.
///
/// # Safety
///
/// See [`scarlet_unikernel_syscall`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn scarlet_unikernel_syscall_u64(
    number: usize,
    arg0: usize,
    arg1: usize,
    arg2: usize,
    arg3: usize,
    arg4: usize,
    arg5: usize,
) -> u64 {
    direct_dispatch(number, [arg0, arg1, arg2, arg3, arg4, arg5])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn unsupported_syscalls_fail_explicitly() {
        assert_eq!(
            direct_dispatch(Syscall::VfsOpen as usize, [0; 6]),
            DIRECT_ERROR as u64
        );
        assert_eq!(
            direct_dispatch(Syscall::StreamRead as usize, [0; 6]),
            DIRECT_ENOSYS as u64
        );
    }
}
