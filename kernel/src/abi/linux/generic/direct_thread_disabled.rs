//! Threads without the scheduler component: there is one execution context.

use super::{direct, errno};

/// The initial thread is the only one, so its exit ends the image.
pub(super) fn exit(status: i32, _address: usize, _length: usize) -> ! {
    direct::halt_with_status(status, "exit")
}

/// Fails with `EAGAIN`, like a system that cannot create another thread.
/// `kernel/Cargo.toml` names this symbol: `cargo scarlet` selects the scheduler
/// for an image that contains it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn scarlet_unikernel_linux_clone_thread(
    _function: usize,
    _argument: usize,
    _stack: usize,
    _stack_size: usize,
    _parent_tid: usize,
    _thread_pointer: usize,
    _clear_tid: usize,
) -> isize {
    -(errno::EAGAIN as isize)
}

/// End the image: the calling thread is the only one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn scarlet_unikernel_linux_exit_unmap(address: usize, length: usize) -> ! {
    exit(0, address, length)
}
