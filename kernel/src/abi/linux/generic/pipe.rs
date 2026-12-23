//! Linux pipe syscalls (minimum implementation)
//!

use crate::{
    abi::linux::generic::{
        LinuxAbi, errno,
        fs::{FD_CLOEXEC, O_CLOEXEC, O_NONBLOCK},
    },
    arch::Trapframe,
    ipc::UnidirectionalPipe,
    library::std::usercopy::copy_to_user,
    object::handle::{AccessMode, HandleMetadata},
    task::mytask,
};

/// Minimal sys_pipe2 implementation for Linux ABI (returns 0 on success, -1 on error)
pub fn sys_pipe2(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return errno::to_result(errno::EIO),
    };

    let pipefd_user = trapframe.get_arg(0);
    let flags = trapframe.get_arg(1) as i32;

    trapframe.increment_pc_next(&task);

    // Validate flags: Linux pipe2 only accepts O_CLOEXEC and O_NONBLOCK.
    let allowed = O_CLOEXEC | O_NONBLOCK;
    if flags & !allowed != 0 {
        return errno::to_result(errno::EINVAL);
    }

    let (read_end, write_end) = UnidirectionalPipe::create_pair(4096);
    let insert = |object, access_mode| {
        let metadata = HandleMetadata {
            access_mode,
            ..HandleMetadata::default()
        };
        task.handle_table.insert_with_metadata(object, metadata)
    };

    let read_handle = match insert(read_end, AccessMode::ReadOnly) {
        Ok(h) => h,
        Err(_) => return errno::to_result(errno::ENFILE),
    };
    let write_handle = match insert(write_end, AccessMode::WriteOnly) {
        Ok(h) => h,
        Err(_) => {
            let _ = task.handle_table.remove(read_handle);
            return errno::to_result(errno::ENFILE);
        }
    };

    let read_fd = match abi.allocate_fd(read_handle as u32) {
        Ok(fd) => fd,
        Err(_) => {
            let _ = task.handle_table.remove(read_handle);
            let _ = task.handle_table.remove(write_handle);
            return errno::to_result(errno::EMFILE);
        }
    };
    let write_fd = match abi.allocate_fd(write_handle as u32) {
        Ok(fd) => fd,
        Err(_) => {
            let _ = abi.remove_fd(read_fd);
            let _ = task.handle_table.remove(read_handle);
            let _ = task.handle_table.remove(write_handle);
            return errno::to_result(errno::EMFILE);
        }
    };

    let mut status_flags: u32 = 0;
    if (flags & O_NONBLOCK) != 0 {
        status_flags |= O_NONBLOCK as u32;
    }

    if abi.set_file_status_flags(read_fd, status_flags).is_err() {
        let _ = abi.remove_fd(write_fd);
        let _ = abi.remove_fd(read_fd);
        let _ = task.handle_table.remove(write_handle);
        let _ = task.handle_table.remove(read_handle);
        return errno::to_result(errno::EMFILE);
    }
    // fdopen("w") checks F_GETFL's access mode before accepting a pipe.
    // The write endpoint must advertise O_WRONLY, not the default O_RDONLY.
    if abi
        .set_file_status_flags(write_fd, status_flags | 1)
        .is_err()
    {
        let _ = abi.remove_fd(write_fd);
        let _ = abi.remove_fd(read_fd);
        let _ = task.handle_table.remove(write_handle);
        let _ = task.handle_table.remove(read_handle);
        return errno::to_result(errno::EMFILE);
    }

    if (flags & O_CLOEXEC) != 0 {
        let _ = abi.set_fd_flags(read_fd, FD_CLOEXEC);
        let _ = abi.set_fd_flags(write_fd, FD_CLOEXEC);
    }

    if let Some(obj) = task.handle_table.get(read_handle) {
        if let Some(sel) = obj.as_selectable() {
            sel.set_nonblocking((flags & O_NONBLOCK) != 0);
        }
    }
    if let Some(obj) = task.handle_table.get(write_handle) {
        if let Some(sel) = obj.as_selectable() {
            sel.set_nonblocking((flags & O_NONBLOCK) != 0);
        }
    }

    let mut descriptors = [0; 8];
    descriptors[..4].copy_from_slice(&(read_fd as u32).to_ne_bytes());
    descriptors[4..].copy_from_slice(&(write_fd as u32).to_ne_bytes());
    if copy_to_user(&task, pipefd_user, &descriptors).is_err() {
        let _ = abi.remove_fd(write_fd);
        let _ = abi.remove_fd(read_fd);
        let _ = task.handle_table.remove(write_handle);
        let _ = task.handle_table.remove(read_handle);
        return errno::to_result(errno::EFAULT);
    }

    0
}
