//! Linux terminal handling without the terminal component.
//!
//! Without it no object is a terminal: terminal ioctls fail with `ENOTTY`,
//! there is no controlling terminal, and opens are not checked against one.
//! The console stays a plain stream.

use crate::device::char::tty::TtyDevice;
use crate::object::KernelObject;
use alloc::sync::Weak;

/// Get window size, the request `write` uses to ask whether an object is a
/// terminal.
pub const TIOCGWINSZ: u32 = 0x5413;

/// Not a terminal request: the caller reports `ENOTTY`.
pub fn handle_ioctl(
    _request: u32,
    _arg: usize,
    _kernel_object: &KernelObject,
) -> Result<Option<usize>, ()> {
    Ok(None)
}

pub fn is_tty_ioctl_target(_request: u32, _kernel_object: &KernelObject) -> bool {
    false
}

pub fn controlling_tty_path(
    _task: &crate::task::Task,
    _vfs: &crate::fs::vfs_v2::manager::VfsManager,
) -> Option<alloc::string::String> {
    None
}

pub fn is_controlling_tty_object(_task: &crate::task::Task, _object: &KernelObject) -> bool {
    false
}

pub fn try_auto_acquire_controlling_tty(_kernel_object: &KernelObject) {}

pub fn check_open_allowed(_kernel_object: &KernelObject) -> Result<(), ()> {
    Ok(())
}

pub(crate) fn unclaimed_terminal(
    _kernel_object: &KernelObject,
) -> Result<Weak<TtyDevice>, &'static str> {
    Err("not a terminal")
}

pub(crate) fn attach_controlling_terminal(
    _task: &crate::task::Task,
    _terminal: &Weak<TtyDevice>,
) -> Result<(), &'static str> {
    Err("not a terminal")
}
