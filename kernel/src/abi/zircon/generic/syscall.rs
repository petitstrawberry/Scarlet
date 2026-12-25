//! The system calls, and the only definition of their numbers and symbols.

use crate::{library::std::usercopy::copy_from_user, task::Task};
use core::fmt::Write;

/// A system call: the calling task and the argument registers in, the status
/// out.
pub(super) type Handler = fn(&Task, &[usize; 8]) -> i32;

/// Every system call. A call's number is its index here; the vDSO exports it
/// under this name and under the name with `_` in front.
pub(super) const SYSCALLS: &[(&str, Handler)] = &[
    ("zx_process_exit", process_exit),
    ("zx_debug_write", debug_write),
];

pub(super) const ZX_OK: i32 = 0;
pub(super) const ZX_ERR_INVALID_ARGS: i32 = -10;

/// `void zx_process_exit(int64_t retcode)`
fn process_exit(task: &Task, arguments: &[usize; 8]) -> i32 {
    // Scarlet keeps 32 bits of an exit status.
    task.request_deferred_exit_group(arguments[0] as i32);
    ZX_OK
}

/// `zx_status_t zx_debug_write(const char* buffer, size_t buffer_size)`
fn debug_write(task: &Task, arguments: &[usize; 8]) -> i32 {
    let (mut address, mut left) = (arguments[0], arguments[1]);
    let mut buffer = [0u8; 256];
    // Bytes at the start of `buffer` that begin a character still incomplete.
    let mut held = 0;
    while left != 0 {
        let count = left.min(buffer.len() - held);
        if copy_from_user(task, address, &mut buffer[held..held + count]).is_err() {
            return ZX_ERR_INVALID_ARGS;
        }
        (address, left) = (address + count, left - count);
        let filled = held + count;
        let ready = if left == 0 {
            filled
        } else {
            complete_text(&buffer[..filled])
        };
        crate::print!("{}", Text(&buffer[..ready]));
        buffer.copy_within(ready..filled, 0);
        held = filled - ready;
    }
    ZX_OK
}

/// How much of `bytes` to print before more follow: all but a character cut
/// off at the end.
fn complete_text(bytes: &[u8]) -> usize {
    match bytes.utf8_chunks().last() {
        Some(last)
            if core::str::from_utf8(last.invalid())
                .is_err_and(|error| error.error_len().is_none()) =>
        {
            bytes.len() - last.invalid().len()
        }
        _ => bytes.len(),
    }
}

/// Bytes from a program, with whatever is not UTF-8 replaced.
struct Text<'a>(&'a [u8]);

impl core::fmt::Display for Text<'_> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for chunk in self.0.utf8_chunks() {
            formatter.write_str(chunk.valid())?;
            if !chunk.invalid().is_empty() {
                formatter.write_char(char::REPLACEMENT_CHARACTER)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn debug_text_holds_back_only_a_cut_off_character() {
        assert_eq!(complete_text(b""), 0);
        assert_eq!(complete_text(b"abc"), 3);
        assert_eq!(complete_text("aあ".as_bytes()), 4);
        assert_eq!(complete_text(&"aあ".as_bytes()[..3]), 1);
        assert_eq!(complete_text(b"a\xff"), 2);
        assert_eq!(alloc::format!("{}", Text(b"a\xffb")), "a\u{fffd}b");
    }
}
