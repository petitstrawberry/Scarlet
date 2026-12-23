//! `fcntl` byte-range locks, for APT/dpkg, Wine and systemd. A process owns
//! the POSIX ones and an open file description the `F_OFD_*` ones.
//! Sleeping acquisition on contention is explicitly unsupported. These
//! locks are independent of BSD flock's open-description-owned registry.

use super::fs::{F_GETLK, F_OFD_GETLK, F_OFD_SETLK, F_OFD_SETLKW, F_SETLKW};
use super::{LinuxAbi, errno};
use crate::fs::vfs_v2::{
    core::VfsFileObject,
    range_lock::{Mode, Range, file_key},
};
use scarlet_abi::ERRNO_EAGAIN;

const F_RDLCK: i16 = 0;
const F_WRLCK: i16 = 1;
const F_UNLCK: i16 = 2;

#[repr(C)]
#[derive(Clone, Copy)]
struct LinuxFlock {
    kind: i16,
    whence: i16,
    pad: u32,
    start: i64,
    len: i64,
    pid: i32,
    pad2: u32,
}

pub(super) fn fcntl(
    abi: &LinuxAbi,
    task: &crate::task::Task,
    fd: usize,
    cmd: u32,
    ptr: usize,
) -> usize {
    let result = (|| {
        let handle = abi.get_handle(fd).ok_or(errno::EBADF)?;
        let object = task.handle_table.get(handle).ok_or(errno::EBADF)?;
        let file = object.as_file().ok_or(errno::EOPNOTSUPP)?;
        let query = matches!(cmd, F_GETLK | F_OFD_GETLK);
        let description = matches!(cmd, F_OFD_GETLK | F_OFD_SETLK | F_OFD_SETLKW);
        let key = file_key(&object).ok_or(errno::EOPNOTSUPP)?;
        let mut bytes = [0; core::mem::size_of::<LinuxFlock>()];
        crate::library::std::usercopy::copy_from_user(task, ptr, &mut bytes)
            .map_err(|_| errno::EFAULT)?;
        let mut lock = unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast::<LinuxFlock>()) };
        let mode = match lock.kind {
            F_RDLCK => Some(Mode::Shared),
            F_WRLCK => Some(Mode::Exclusive),
            F_UNLCK => None,
            _ => return Err(errno::EINVAL),
        };
        if description && lock.pid != 0 {
            return Err(errno::EINVAL);
        }
        // The owner is the open file description or the process.
        let (owner, pid) = if description {
            let file = file
                .as_any()
                .downcast_ref::<VfsFileObject>()
                .ok_or(errno::EOPNOTSUPP)?;
            (file.range_locks(), -1)
        } else {
            (&*abi.record_locks, abi.visible_thread_group_id(task) as i32)
        };
        let base = match lock.whence {
            0 => 0,
            1 => i64::try_from(
                file.seek(crate::fs::SeekFrom::Current(0))
                    .map_err(|_| errno::EINVAL)?,
            )
            .map_err(|_| errno::EOVERFLOW)?,
            2 => i64::try_from(file.metadata().map_err(|_| errno::EIO)?.size)
                .map_err(|_| errno::EOVERFLOW)?,
            _ => return Err(errno::EINVAL),
        };
        let range = Range::new(base, lock.start, lock.len).map_err(|error| error as usize)?;
        if query {
            let mode = mode.ok_or(errno::EINVAL)?;
            if let Some(other) = owner.conflict(key, mode, range) {
                lock.kind = match other.mode {
                    Mode::Shared => F_RDLCK,
                    Mode::Exclusive => F_WRLCK,
                };
                lock.pid = other.pid;
                lock.whence = 0;
                lock.start = other.range.start as i64;
                lock.len = if other.range.end == Range::TOP {
                    0
                } else {
                    (other.range.end - other.range.start) as i64
                };
            } else {
                lock.kind = F_UNLCK; // Remaining fields unchanged.
            }
            let bytes = unsafe {
                core::slice::from_raw_parts(
                    (&lock as *const LinuxFlock).cast(),
                    core::mem::size_of::<LinuxFlock>(),
                )
            };
            crate::library::std::usercopy::copy_to_user(task, ptr, bytes)
                .map_err(|_| errno::EFAULT)?;
        } else {
            let access = abi.get_file_status_flags(fd).unwrap_or(0) & 3;
            if (mode == Some(Mode::Shared) && access == 1)
                || (mode == Some(Mode::Exclusive) && access == 0)
            {
                return Err(errno::EBADF);
            }
            owner
                .update(key, pid, mode, range)
                .map_err(|error| match error {
                    // Waiting is not supported.
                    ERRNO_EAGAIN if matches!(cmd, F_SETLKW | F_OFD_SETLKW) => errno::EOPNOTSUPP,
                    error => error as usize,
                })?;
        }
        Ok(())
    })();
    result.map(|_| 0).unwrap_or_else(errno::to_result)
}
