use core::arch::naked_asm;

use crate::{env, exit};

/// Scarlet Native x86-64 entry point of programs linked with the repository's
/// linker script, which places `.init` first.
#[unsafe(link_section = ".init")]
#[unsafe(export_name = "_entry")]
#[unsafe(naked)]
pub extern "C" fn _entry() {
    naked_asm!("jmp _start");
}

/// Scarlet Native x86-64 process entry point.
///
/// The `x86_64-unknown-scarlet` target links programs with this entry, without
/// `_entry`. The loader enters with argc in RDI, argv in RSI and the stack
/// pointer aligned to 16 bytes. The call gives `start` the alignment that a
/// function expects.
#[unsafe(link_section = ".init")]
#[unsafe(export_name = "_start")]
#[unsafe(naked)]
pub unsafe extern "C" fn _start(argc: usize, argv: *const *const u8) -> ! {
    naked_asm!("xor ebp, ebp", "call {start}", "ud2", start = sym start);
}

unsafe extern "Rust" {
    fn main() -> i32;
}

/// Start the program.
///
/// # Arguments
///
/// * `argc` - Argument count supplied by the Scarlet ABI loader.
/// * `argv` - Argument vector pointer supplied by the Scarlet ABI loader.
///
/// # Safety
///
/// The loader must provide `argc` and `argv` according to the Scarlet Native
/// process-start ABI.
unsafe extern "C" fn start(argc: usize, argv: *const *const u8) -> ! {
    // envp starts right after argv[], which has argc + 1 entries with its null.
    let envp = if argv.is_null() {
        core::ptr::null()
    } else {
        // SAFETY: The Scarlet loader guarantees `argv` points to an argc-sized
        // array followed by a null terminator and envp array.
        unsafe { argv.add(argc + 1) }
    };

    // SAFETY: `start` is only entered by the Scarlet ABI loader, which sets up
    // argc/argv/envp before transferring control.
    unsafe {
        env::init_env(argc, argv, envp);
    }

    // SAFETY: Scarlet `no_main` executables provide `extern "Rust" fn main`.
    let ret = unsafe { main() };
    exit(ret);
}

/// Get the current thread's TLS (Thread Local Storage) pointer.
///
/// The pointer is the base of FS, which user code cannot read directly: the
/// kernel does not enable RDFSBASE. A native TLS header has a pointer to itself
/// at offset 0, but reading it faults while the pointer is not set, and the
/// TLS blocks of the `no_std` library have no such header.
///
/// # Returns
/// The current TLS base pointer, or 0 if not set
#[inline]
pub fn arch_tls_pointer() -> usize {
    // SAFETY: This operation takes no arguments and returns a scalar.
    unsafe { scarlet_sys::syscall0(scarlet_sys::Syscall::GetTls) }
}

/// Set the current thread's TLS pointer
///
/// # Arguments
/// * `ptr` - The new TLS base pointer
///
/// # Safety
///
/// `ptr` must identify the current thread's correctly initialized TLS block,
/// valid until replacement or thread exit. Replacing TLS must not invalidate
/// live thread-local references or the runtime's thread state.
pub unsafe fn arch_set_tls_pointer(ptr: usize) {
    // SAFETY: The caller guarantees initialized, live TLS backing and safe replacement of the current thread's TLS.
    unsafe { scarlet_sys::syscall1(scarlet_sys::Syscall::SetTls, ptr) };
}
