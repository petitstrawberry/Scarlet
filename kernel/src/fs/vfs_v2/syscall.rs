//! VFS v2 System Call Interface
//!
//! This module implements system call handlers for VFS v2, providing the user-space
//! interface to filesystem operations. All system calls follow capability-based
//! semantics and work with the task's VFS namespace.
//!
//! ## Supported System Calls
//!
//! ### VFS Operations (400-series)
//! - `sys_vfs_open()`: Open files and directories (VfsOpen 400)
//! - `sys_vfs_remove()`: Unified remove for files/directories (VfsRemove 401)
//! - `sys_vfs_create_file()`: Create regular files (VfsCreateFile 402)
//! - `sys_vfs_create_directory()`: Create directories (VfsCreateDirectory 403)
//! - `sys_vfs_change_directory()`: Change working directory (VfsChangeDirectory 404)
//! - `sys_vfs_truncate()`: Truncate files by path (VfsTruncate 405)
//! - `sys_vfs_metadata()`: Get metadata for a filesystem path (VfsMetadata 410)
//! - `sys_vfs_create_hardlink()`: Create a hard link (VfsCreateHardlink 411)
//! - `sys_vfs_symlink_metadata()`: Get metadata without following the final link (VfsSymlinkMetadata 412)
//!
//! ### Filesystem Operations (500-series)
//! - `sys_fs_mount()`: Mount filesystems (FsMount 500)
//! - `sys_fs_umount()`: Unmount filesystems (FsUmount 501)
//! - `sys_fs_pivot_root()`: Change root filesystem (FsPivotRoot 502)
//!
//! ### Utility Operations
//! - (deprecated - use VfsCreateFile 402 instead)
//!
//! ## VFS Namespace Isolation
//!
//! Each task can have its own VFS namespace (`Option<Arc<VfsManager>>`).
//! System calls operate within the task's namespace, enabling containerization
//! and process isolation.
//!
//! ## Error Handling
//!
//! System calls return usize::MAX (-1) on error and appropriate values on success.
//!

use alloc::{string::String, string::ToString, sync::Arc, vec::Vec};

use crate::{
    arch::Trapframe,
    fs::{AbiFileMetadata, FileType},
    library::std::{string::parse_c_string_from_userspace, usercopy::copy_to_user},
    task::mytask,
};

use crate::fs::{MAX_PATH_LENGTH, SeekFrom, VfsManager};

const VFS_O_WRONLY: i32 = 0x1;
const VFS_O_RDWR: i32 = 0x2;
const VFS_O_CREAT: i32 = 0x40;
const VFS_O_EXCL: i32 = 0x80;
const VFS_O_TRUNC: i32 = 0x200;
const VFS_O_APPEND: i32 = 0x400;

/// Error mapping for new Native filesystem operations. Legacy operations keep
/// their -1 contract so existing binaries cannot mistake an errno for a handle.
pub(crate) fn fs_errno(error: crate::fs::FileSystemError) -> usize {
    use crate::fs::FileSystemErrorKind::*;
    use scarlet_abi::fs::*;
    let errno = match error.kind {
        NotFound => ERRNO_ENOENT,
        PermissionDenied => ERRNO_EACCES,
        AlreadyExists | FileExists => ERRNO_EEXIST,
        NotADirectory => ERRNO_ENOTDIR,
        IsADirectory => ERRNO_EISDIR,
        NoSpace => ERRNO_ENOSPC,
        ReadOnly => ERRNO_EROFS,
        Busy => ERRNO_EBUSY,
        DirectoryNotEmpty => ERRNO_ENOTEMPTY,
        CrossDevice => ERRNO_EXDEV,
        TooManySymlinks => ERRNO_ELOOP,
        ValueOverflow => ERRNO_EOVERFLOW,
        NotSupported => scarlet_abi::ERRNO_EOPNOTSUPP,
        InvalidPath | InvalidOperation | InvalidData | NotAFile => scarlet_abi::ERRNO_EINVAL,
        IoError | DeviceError | BrokenFileSystem => scarlet_abi::ERRNO_EIO,
    };
    (-(errno as isize)) as usize
}

pub(crate) fn pathname_errno(error: crate::library::std::string::StringConversionError) -> usize {
    use crate::library::std::string::StringConversionError;
    let errno = match error {
        StringConversionError::ExceedsMaxLength => scarlet_abi::fs::ERRNO_ENAMETOOLONG,
        StringConversionError::Utf8Error => scarlet_abi::ERRNO_EINVAL,
        _ => scarlet_abi::fs::ERRNO_EFAULT,
    };
    (-(errno as isize)) as usize
}

/// VfsCanonicalize(path, output, capacity): no NUL, no partial output on ERANGE.
pub fn sys_vfs_canonicalize(tf: &mut Trapframe) -> usize {
    use scarlet_abi::fs::*;
    let task = mytask().unwrap();
    let (path_ptr, output, capacity) = (tf.get_arg(0), tf.get_arg(1), tf.get_arg(2));
    tf.increment_pc_next(&task);
    let path = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(error) => return pathname_errno(error),
    };
    let Some(vfs) = task.get_vfs() else {
        return (-(scarlet_abi::ERRNO_EIO as isize)) as usize;
    };
    let path = match vfs.canonicalize(&path) {
        Ok(path) => path,
        Err(error) => return fs_errno(error),
    };
    if path.len() >= MAX_PATH_LENGTH {
        return (-(ERRNO_ENAMETOOLONG as isize)) as usize;
    }
    if path.len() > capacity {
        return (-(ERRNO_ERANGE as isize)) as usize;
    }
    if copy_to_user(&task, output, path.as_bytes()).is_err() {
        return (-(ERRNO_EFAULT as isize)) as usize;
    }
    path.len()
}

pub(crate) fn read_file_times(
    task: &crate::task::Task,
    address: usize,
) -> Result<crate::fs::FileTimeUpdate, usize> {
    use scarlet_abi::fs::*;
    let mut bytes = [0u8; core::mem::size_of::<RawFileTimes>()];
    crate::library::std::usercopy::copy_from_user(task, address, &mut bytes)
        .map_err(|_| (-(ERRNO_EFAULT as isize)) as usize)?;
    // SAFETY: the full fixed-size integer-only record was copied above.
    let raw = unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast::<RawFileTimes>()) };
    if !raw.valid() {
        return Err((-(scarlet_abi::ERRNO_EINVAL as isize)) as usize);
    }
    Ok(crate::fs::FileTimeUpdate {
        accessed: (raw.flags & FILE_TIMES_ACCESSED != 0).then_some(raw.accessed),
        modified: (raw.flags & FILE_TIMES_MODIFIED != 0).then_some(raw.modified),
    })
}

/// VfsSetTimes(path, RawFileTimes*, flags, base). Absolute paths ignore base;
/// CURRENT_DIRECTORY uses cwd; other values must name an open VFS directory.
pub fn sys_vfs_set_times(tf: &mut Trapframe) -> usize {
    use scarlet_abi::fs::*;
    let task = mytask().unwrap();
    let (path_ptr, times_ptr, flags) = (tf.get_arg(0), tf.get_arg(1), tf.get_arg(2));
    let base = tf.get_arg(3);
    tf.increment_pc_next(&task);
    if flags & !FILE_TIMES_NOFOLLOW != 0 {
        return (-(scarlet_abi::ERRNO_EINVAL as isize)) as usize;
    }
    let times = match read_file_times(&task, times_ptr) {
        Ok(times) => times,
        Err(error) => return error,
    };
    let path = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(error) => return pathname_errno(error),
    };
    let Some(vfs) = task.get_vfs() else {
        return (-(scarlet_abi::ERRNO_EIO as isize)) as usize;
    };
    let options = super::manager::PathResolutionOptions {
        no_follow: flags & FILE_TIMES_NOFOLLOW != 0,
    };
    let resolved = if path.starts_with('/') || base == CURRENT_DIRECTORY {
        vfs.resolve_path_with_options(&path, &options)
    } else {
        let Some(object) = u32::try_from(base)
            .ok()
            .and_then(|handle| task.handle_table.get(handle))
        else {
            return (-(scarlet_abi::ERRNO_EBADF as isize)) as usize;
        };
        let Some(file) = object.as_file() else {
            return (-(ERRNO_ENOTDIR as isize)) as usize;
        };
        let Some(file) = file.as_any().downcast_ref::<super::core::VfsFileObject>() else {
            return (-(ERRNO_ENOTDIR as isize)) as usize;
        };
        vfs.resolve_path_from_with_options(
            file.get_vfs_entry(),
            file.get_mount_point(),
            &path,
            &options,
        )
    };
    match resolved.and_then(|(entry, mount)| {
        mount.check_writable()?;
        entry.node().set_times(times)
    }) {
        Ok(()) => 0,
        Err(error) => fs_errno(error),
    }
}

/// Open a file or directory using VFS (VfsOpen)
///
/// This system call opens a file or directory at the specified path using the VFS layer.
/// `O_CREAT | O_EXCL` creates and opens a new regular file in one VFS operation,
/// rejecting existing final entries, including dangling symlinks. `O_CREAT`
/// alone does not create a file. Failed open/handle insertion does not roll back
/// creation, and errors are not distinguished by errno in this native syscall.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to the null-terminated path string
/// * `trapframe.get_arg(1)` - Open flags (O_RDONLY, O_WRONLY, O_RDWR, etc.)
/// * `trapframe.get_arg(2)` - Reserved mode argument; currently ignored. Exclusive
///   creation passes mode `0o644` to the filesystem.
///
/// # Returns
///
/// * Handle number on success
/// * `usize::MAX` on error (file not found, permission denied, etc.)
pub fn sys_vfs_open(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let path_ptr = trapframe.get_arg(0);
    let _flags = trapframe.get_arg(1) as i32;
    let _mode = trapframe.get_arg(2) as i32;

    // Increment PC to avoid infinite loop if open fails
    trapframe.increment_pc_next(&task);

    let path_str = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        // Exclusive creation resolves the original path under the VFS namespace
        // lock. Lexical normalization would erase trailing slashes or `..`
        // after a symlink before the VFS can validate/resolve them.
        Ok(s) if _flags & (VFS_O_CREAT | VFS_O_EXCL) == (VFS_O_CREAT | VFS_O_EXCL) => s,
        Ok(s) => match to_absolute_path_v2(&task, &s) {
            Ok(abs) => abs,
            Err(_) => return usize::MAX,
        },
        Err(_) => return usize::MAX,
    };

    // Try to open the file using VFS
    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return usize::MAX, // VFS not initialized
    };
    let file_obj = vfs.open(&path_str, _flags as u32);
    match file_obj {
        Ok(kernel_obj) => {
            if let Some(file) = kernel_obj.as_file() {
                if (_flags & VFS_O_TRUNC) != 0 {
                    let writable = (_flags & VFS_O_WRONLY) != 0 || (_flags & VFS_O_RDWR) != 0;
                    if !writable || file.truncate(0).is_err() {
                        return usize::MAX;
                    }
                }

                if (_flags & VFS_O_APPEND) != 0 && file.seek(SeekFrom::End(0)).is_err() {
                    return usize::MAX;
                }
            } else if (_flags & (VFS_O_TRUNC | VFS_O_APPEND)) != 0 {
                return usize::MAX;
            }

            // Use simplified handle role classification
            use crate::object::handle::{AccessMode, HandleMetadata, HandleType};

            // For now, all opened files are classified as Regular usage
            // Future enhancements could infer specific roles based on path patterns,
            // but keeping it simple with the 3-category system: IpcChannel, StandardInputOutput, Regular
            let handle_type = HandleType::Regular;

            // Infer access mode from flags (simplified - full implementation would parse all open flags)
            let access_mode = if _flags & VFS_O_WRONLY != 0 {
                // O_WRONLY-like
                AccessMode::WriteOnly
            } else if _flags & VFS_O_RDWR != 0 {
                // O_RDWR-like
                AccessMode::ReadWrite
            } else {
                AccessMode::ReadOnly // Default
            };

            let metadata = HandleMetadata {
                handle_type,
                access_mode,
                special_semantics: None, // Could be inferred from flags like O_CLOEXEC
            };

            let handle = task.handle_table.insert_with_metadata(kernel_obj, metadata);
            match handle {
                Ok(handle) => handle as usize,
                Err(_) => usize::MAX, // Handle table full
            }
        }
        Err(_) => usize::MAX, // File open error
    }
}

/// Truncate a file by path (VfsTruncate)
///
/// This system call truncates a file at the specified path to the given length.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to the null-terminated path string
/// * `trapframe.get_arg(1)` - New length for the file
///
/// # Returns
///
/// * `0` on success
/// * `usize::MAX` on error (file not found, permission denied, etc.)
pub fn sys_vfs_truncate(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let path_ptr = trapframe.get_arg(0);
    let length = crate::syscall::u64_arg(trapframe, 1);

    trapframe.increment_pc_next(&task);

    let path_str: String = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        Ok(s) => match to_absolute_path_v2(&task, &s) {
            Ok(abs_path) => abs_path,
            Err(_) => return usize::MAX,
        },
        Err(_) => return usize::MAX,
    };

    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return usize::MAX, // VFS not initialized
    };

    let file_obj = match vfs.open(&path_str, 0x1) {
        // O_WRONLY: truncate is a write operation
        Ok(obj) => obj,
        Err(_) => return usize::MAX,
    };
    let file = match file_obj.as_file() {
        Some(f) => f,
        None => return usize::MAX,
    };
    match file.truncate(length) {
        Ok(_) => 0,
        Err(_) => usize::MAX, // -1
    }
}

/// Get metadata for a filesystem path, following symbolic links (VfsMetadata).
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to the null-terminated path string
/// * `trapframe.get_arg(1)` - Pointer to an `AbiFileMetadata` output buffer
///
/// # Returns
///
/// * `0` on success
/// * `usize::MAX` on error (file not found, invalid pointer, etc.)
pub fn sys_vfs_metadata(trapframe: &mut Trapframe) -> usize {
    vfs_metadata(trapframe, false, false)
}

/// Get metadata without following the final symbolic link (VfsSymlinkMetadata).
///
/// Arguments and return values are identical to [`sys_vfs_metadata`]. Links in
/// parent components are followed; a dangling final link can be queried.
pub fn sys_vfs_symlink_metadata(trapframe: &mut Trapframe) -> usize {
    vfs_metadata(trapframe, true, false)
}

pub fn sys_vfs_metadata_with_status(trapframe: &mut Trapframe) -> usize {
    let flags = trapframe.get_arg(2);
    if flags > 1 {
        trapframe.increment_pc_next(&mytask().unwrap());
        return (-(scarlet_abi::ERRNO_EINVAL as isize)) as usize;
    }
    vfs_metadata(trapframe, flags != 0, true)
}

fn vfs_metadata(trapframe: &mut Trapframe, no_follow: bool, detailed: bool) -> usize {
    let failure = |errno| if detailed { errno } else { usize::MAX };
    let task = mytask().unwrap();
    let path_ptr = trapframe.get_arg(0);
    let metadata_ptr = trapframe.get_arg(1);

    trapframe.increment_pc_next(&task);

    // Let VFS resolve relative paths and `..` after symbolic links.
    let path_str = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        Ok(s) => s,
        Err(error) => return failure(pathname_errno(error)),
    };

    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return failure((-(scarlet_abi::ERRNO_EIO as isize)) as usize),
    };

    let result = if no_follow {
        vfs.symlink_metadata(&path_str)
    } else {
        vfs.metadata(&path_str)
    };
    let metadata = match result {
        Ok(metadata) => AbiFileMetadata::from_metadata(&metadata),
        Err(error) => return failure(fs_errno(error)),
    };

    // SAFETY: `metadata` is a plain `repr(C)` byte record and is only read for
    // the duration of this copy into the caller-provided buffer.
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&metadata as *const AbiFileMetadata).cast::<u8>(),
            core::mem::size_of::<AbiFileMetadata>(),
        )
    };

    match copy_to_user(&task, metadata_ptr, bytes) {
        Ok(()) => 0,
        Err(_) => failure((-(scarlet_abi::fs::ERRNO_EFAULT as isize)) as usize),
    }
}

/// Create a hard link through VFS (VfsCreateHardlink).
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to the null-terminated source path string
/// * `trapframe.get_arg(1)` - Pointer to the null-terminated target path string
///
/// # Returns
///
/// * `0` on success
/// * `usize::MAX` on error
pub fn sys_vfs_create_hardlink(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let source_path_ptr = trapframe.get_arg(0);
    let target_path_ptr = trapframe.get_arg(1);

    trapframe.increment_pc_next(&task);

    let source_path = match parse_c_string_from_userspace(&task, source_path_ptr, MAX_PATH_LENGTH) {
        Ok(s) => match to_absolute_path_v2(&task, &s) {
            Ok(abs) => abs,
            Err(_) => return usize::MAX,
        },
        Err(_) => return usize::MAX,
    };

    let target_path = match parse_c_string_from_userspace(&task, target_path_ptr, MAX_PATH_LENGTH) {
        Ok(s) => match to_absolute_path_v2(&task, &s) {
            Ok(abs) => abs,
            Err(_) => return usize::MAX,
        },
        Err(_) => return usize::MAX,
    };

    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return usize::MAX,
    };

    match vfs.create_hardlink(&source_path, &target_path) {
        Ok(()) => 0,
        Err(_) => usize::MAX,
    }
}

/// Create a regular file using VFS (VfsCreateFile)
///
/// This system call creates a new regular file at the specified path using the VFS layer.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to the null-terminated path string
/// * `trapframe.get_arg(1)` - File mode (reserved for future use)
///
/// # Returns
///
/// * `0` on success
/// * `usize::MAX` on error (path already exists, permission denied, etc.)
pub fn sys_vfs_create_file(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let path_ptr = trapframe.get_arg(0);
    let _mode = trapframe.get_arg(1) as i32;

    trapframe.increment_pc_next(&task);

    let path_str = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        Ok(s) => match to_absolute_path_v2(&task, &s) {
            Ok(abs_path) => abs_path,
            Err(_) => return usize::MAX,
        },
        Err(_) => return usize::MAX,
    };

    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return usize::MAX, // VFS not initialized
    };

    match vfs.create_file(&path_str, FileType::RegularFile) {
        Ok(_) => 0,
        Err(_) => usize::MAX, // -1
    }
}

/// Create a directory using VFS (VfsCreateDirectory)
///
/// This system call creates a new directory at the specified path using the VFS layer.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to the null-terminated path string
///
/// # Returns
///
/// * `0` on success
/// * `usize::MAX` on error (path already exists, permission denied, etc.)
pub fn sys_vfs_create_directory(trapframe: &mut Trapframe) -> usize {
    vfs_create_directory(trapframe, false)
}

pub fn sys_vfs_create_directory_with_status(trapframe: &mut Trapframe) -> usize {
    vfs_create_directory(trapframe, true)
}

fn vfs_create_directory(trapframe: &mut Trapframe, detailed: bool) -> usize {
    let failure = |errno| if detailed { errno } else { usize::MAX };
    let task = mytask().unwrap();
    let path_ptr = trapframe.get_arg(0);

    trapframe.increment_pc_next(&task);

    let path_str = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(error) => return failure(pathname_errno(error)),
    };
    if path_str.is_empty() {
        return failure((-(scarlet_abi::fs::ERRNO_ENOENT as isize)) as usize);
    }

    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return failure((-(scarlet_abi::ERRNO_EIO as isize)) as usize),
    };

    match vfs.create_dir(&path_str) {
        Ok(_) => 0,
        Err(error) => failure(fs_errno(error)),
    }
}

/// Mount a filesystem (FsMount)
///
/// This system call mounts a filesystem at the specified target path.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to source path (device/filesystem)
/// * `trapframe.get_arg(1)` - Pointer to target mount point path
/// * `trapframe.get_arg(2)` - Pointer to filesystem type string
/// * `trapframe.get_arg(3)` - Mount flags
/// * `trapframe.get_arg(4)` - Pointer to mount data/options
///
/// # Returns
///
/// * `0` on success
/// * `usize::MAX` on error (invalid path, filesystem not supported, etc.)
pub fn sys_fs_mount(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let source_ptr = trapframe.get_arg(0);
    let target_ptr = trapframe.get_arg(1);
    let fstype_ptr = trapframe.get_arg(2);
    let flags_raw = trapframe.get_arg(3);
    let data_ptr = trapframe.get_arg(4);

    trapframe.increment_pc_next(&task);
    let flags = match u32::try_from(flags_raw) {
        Ok(flags) => flags,
        Err(_) => return usize::MAX,
    };
    if super::mount_tree::MountRestrictions::from_bits(flags).is_err() {
        return usize::MAX;
    }

    let source_str = match parse_c_string_from_userspace(&task, source_ptr, MAX_PATH_LENGTH) {
        Ok(s) => s,
        Err(_) => return usize::MAX,
    };

    let target_str = match parse_c_string_from_userspace(&task, target_ptr, MAX_PATH_LENGTH) {
        Ok(s) => s,
        Err(_) => return usize::MAX,
    };

    let fstype_str = match parse_c_string_from_userspace(&task, fstype_ptr, MAX_PATH_LENGTH) {
        Ok(s) => s,
        Err(_) => return usize::MAX,
    };

    let data_str = if data_ptr != 0 {
        match parse_c_string_from_userspace(&task, data_ptr, MAX_PATH_LENGTH) {
            Ok(s) => Some(s),
            Err(_) => return usize::MAX,
        }
    } else {
        None
    };

    // Get VFS reference
    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return usize::MAX,
    };

    // Handle different mount types
    let _composition = crate::executor::syscall::lock_composition();
    if !crate::executor::syscall::may_manage_view(&task, &vfs.view())
        || fstype_str == "overlay"
        || (crate::executor::syscall::is_root_path(&vfs, &target_str)
            && !task
                .bootstrap_environment
                .load(core::sync::atomic::Ordering::Acquire))
    {
        return usize::MAX;
    }
    match fstype_str.as_str() {
        "bind" => {
            // Handle bind mount - this is a special case handled by VFS
            if flags != 0 {
                return usize::MAX;
            }
            match vfs.bind_mount(&source_str, &target_str) {
                Ok(_) => 0,
                Err(_) => usize::MAX,
            }
        }
        _ => {
            // Handle filesystem creation using drivers
            let options = data_str.unwrap_or_default();
            match create_filesystem_and_mount(
                &vfs,
                &fstype_str,
                &target_str,
                &options,
                flags as u32,
            ) {
                Ok(_) => 0,
                Err(_) => usize::MAX,
            }
        }
    }
}

// Helper function to parse overlay mount options
#[allow(dead_code)]
fn parse_overlay_options(data: &str) -> Result<(Option<String>, Vec<String>), ()> {
    let mut upperdir = None;
    let mut lowerdirs = Vec::new();

    for option in data.split(',') {
        if let Some(value) = option.strip_prefix("upperdir=") {
            upperdir = Some(value.to_string());
        } else if let Some(value) = option.strip_prefix("lowerdir=") {
            // Multiple lowerdirs can be separated by ':'
            for lowerdir in value.split(':') {
                lowerdirs.push(lowerdir.to_string());
            }
        }
    }

    if lowerdirs.is_empty() {
        return Err(()); // At least one lowerdir is required
    }

    Ok((upperdir, lowerdirs))
}

/// Create a filesystem using the driver and mount it
///
/// This function uses the new driver-based approach where option parsing
/// is delegated to the filesystem driver, and registration is handled
/// by sys_mount.
fn create_filesystem_and_mount(
    vfs: &crate::fs::VfsManager,
    fstype: &str,
    target: &str,
    options: &str,
    flags: u32,
) -> Result<(), crate::fs::FileSystemError> {
    use crate::fs::get_fs_driver_manager;
    let driver_manager = get_fs_driver_manager();
    // v2: directly create FS as Arc and mount it
    let filesystem = driver_manager.create_from_option_string(fstype, options)?;
    vfs.mount(filesystem, target, flags)?;
    Ok(())
}

/// Unmount a filesystem (FsUmount)
///
/// This system call unmounts a filesystem at the specified path.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to target path to unmount
/// * `trapframe.get_arg(1)` - Unmount flags (reserved for future use)
///
/// # Returns
///
/// * `0` on success
/// * `usize::MAX` on error (path not found, filesystem busy, etc.)
pub fn sys_fs_umount(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let target_ptr = trapframe.get_arg(0);
    let _flags = trapframe.get_arg(1) as u32; // Reserved for future use

    trapframe.increment_pc_next(&task);

    let target_str: String = match parse_c_string_from_userspace(&task, target_ptr, MAX_PATH_LENGTH)
    {
        Ok(s) => match to_absolute_path_v2(&task, &s) {
            Ok(abs_path) => abs_path,
            Err(_) => return usize::MAX,
        },
        Err(_) => return usize::MAX,
    };

    // Get VFS reference
    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return usize::MAX,
    };

    // Perform umount operation
    let _composition = crate::executor::syscall::lock_composition();
    if !crate::executor::syscall::may_manage_view(&task, &vfs.view())
        || crate::executor::syscall::is_root_path(&vfs, &target_str)
    {
        return usize::MAX;
    }
    match vfs.unmount(&target_str) {
        Ok(_) => 0,
        Err(_) => usize::MAX,
    }
}

///
/// This system call mounts a filesystem at the specified target path.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to source path (device/filesystem)
/// * `trapframe.get_arg(1)` - Pointer to target mount point path
/// * `trapframe.get_arg(2)` - Pointer to filesystem type string
/// * `trapframe.get_arg(3)` - Mount flags
/// * `trapframe.get_arg(4)` - Pointer to mount data/options
///
/// # Returns
///
/// * `0` on success
/// * `usize::MAX` on error (invalid path, filesystem not supported, etc.)
/// Unmount a filesystem (FsUmount)
///
/// This system call unmounts a filesystem at the specified path.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to target path to unmount
/// * `trapframe.get_arg(1)` - Unmount flags (reserved for future use)
///
/// # Returns
///
/// * `0` on success
/// * `usize::MAX` on error (path not found, filesystem busy, etc.)
/// Change root filesystem (FsPivotRoot)
///
/// This system call changes the root filesystem of the calling process.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to new root path
/// * `trapframe.get_arg(1)` - Pointer to old root mount point
///
/// # Returns
///
/// * `0` on success
/// * `usize::MAX` on error (invalid path, operation not permitted, etc.)
pub fn sys_fs_pivot_root(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let new_root_ptr = trapframe.get_arg(0);
    let old_root_ptr = trapframe.get_arg(1);

    trapframe.increment_pc_next(&task);
    // A regular process changes roots by executing in a newly built Environment.
    // In-place pivot is restricted to the pre-Environment bootstrap.
    if !task
        .bootstrap_environment
        .load(core::sync::atomic::Ordering::Acquire)
    {
        return usize::MAX;
    }

    let new_root_str: String =
        match parse_c_string_from_userspace(&task, new_root_ptr, MAX_PATH_LENGTH) {
            Ok(s) => match to_absolute_path_v2(&task, &s) {
                Ok(abs_path) => abs_path,
                Err(_) => return usize::MAX,
            },
            Err(_) => return usize::MAX,
        };

    let old_root_str: String =
        match parse_c_string_from_userspace(&task, old_root_ptr, MAX_PATH_LENGTH) {
            Ok(s) => match to_absolute_path_v2(&task, &s) {
                Ok(abs_path) => abs_path,
                Err(_) => return usize::MAX,
            },
            Err(_) => return usize::MAX,
        };

    // Get current VFS reference - pivot_root requires isolated VFS namespace
    let current_vfs = match task.vfs.read().clone() {
        Some(vfs) => vfs.clone(),
        None => {
            // pivot_root requires a task-specific VFS namespace
            // Tasks without VFS should use the global namespace, but pivot_root
            // is a namespace operation that doesn't make sense in that context
            return usize::MAX;
        }
    };

    // Perform pivot_root by replacing the mount_tree inside the existing VfsManager
    match pivot_root_in_place(&current_vfs, &new_root_str, &old_root_str) {
        Ok(_) => 0,
        Err(e) => {
            crate::println!("Failed to pivot root: {}", e.message);
            usize::MAX // -1
        }
    }
}

/// Pivot root by replacing the mount tree inside the existing VfsManager
///
/// This function implements pivot_root without creating a new VfsManager instance.
/// Instead, it manipulates the mount_tree directly to achieve the same effect.
/// This approach preserves the relationship between the init process and the global VFS.
fn pivot_root_in_place(
    vfs: &Arc<VfsManager>,
    new_root_path: &str,
    old_root_path: &str,
) -> Result<(), crate::fs::FileSystemError> {
    let old_root_path = if old_root_path == new_root_path {
        return Err(crate::fs::FileSystemError {
            kind: crate::fs::FileSystemErrorKind::InvalidPath,
            message: "Old root path cannot be the same as new root path".to_string(),
        });
    } else if old_root_path.starts_with(new_root_path) {
        &old_root_path[new_root_path.len()..]
    } else {
        old_root_path
    };

    let (new_root_entry, parent_mount) = vfs.mount_tree.resolve_mount_point(new_root_path)?;
    let new_root_mount = match parent_mount.get_child(&new_root_entry) {
        Some(child) => child,
        None => {
            return Err(crate::fs::FileSystemError {
                kind: crate::fs::FileSystemErrorKind::InvalidPath,
                message: "New root path is not a mount point".to_string(),
            });
        }
    };

    let old_root_mount = vfs.mount_tree.root_mount.read().clone();
    let old_root_entry = old_root_mount.root.clone();

    let detached =
        parent_mount
            .remove_child(&new_root_entry)
            .ok_or_else(|| crate::fs::FileSystemError {
                kind: crate::fs::FileSystemErrorKind::NotFound,
                message: "New root mount point not found in parent".to_string(),
            })?;
    let new_root_mount = detached;

    *new_root_mount.parent.write() = None;
    *new_root_mount.parent_entry.write() = None;
    *new_root_mount.path.write() = "/".to_string();

    vfs.mount_tree.replace_root(new_root_mount);

    // Create old_root directory if it doesn't exist
    if vfs.resolve_path(old_root_path).is_err() {
        match vfs.create_dir(old_root_path) {
            Ok(_) => {}
            Err(e) if e.kind == crate::fs::FileSystemErrorKind::AlreadyExists => {
                // Directory already exists, which is fine
            }
            Err(e) => return Err(e),
        }
    }

    match vfs.bind_mount_from_entry(old_root_entry, old_root_mount, old_root_path) {
        Ok(_) => {}
        Err(e) => {
            crate::println!("Failed to bind mount old root path: {}", e.message);
            return Err(e);
        }
    }

    Ok(())
}

/// Change current working directory using VFS (VfsChangeDirectory)
///
/// This system call changes the current working directory of the calling task
/// to the specified path using the VFS layer.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to the null-terminated path string
///
/// # Returns
///
/// * `0` on success
/// * `usize::MAX` on error (path not found, not a directory, etc.)
pub fn sys_vfs_change_directory(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let path_ptr = trapframe.get_arg(0);

    // Increment PC to avoid infinite loop if chdir fails
    trapframe.increment_pc_next(&task);

    let path = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        Ok(p) => p,
        Err(_) => return usize::MAX,
    };

    // Get the VFS manager (either task-specific or global)
    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return usize::MAX,
    };

    // Resolve absolute path
    let absolute_path = match to_absolute_path_v2(&task, &path) {
        Ok(path) => path,
        Err(_) => return usize::MAX,
    };

    // set_cwd_by_path resolves the path and checks that it is a directory.
    match vfs.set_cwd_by_path(&absolute_path) {
        Ok(()) => 0,
        Err(_) => usize::MAX,
    }
}

/// Remove a file or directory (unified VfsRemove)
///
/// This system call provides a unified interface for removing both files and directories,
/// replacing the traditional separate `unlink` (for files) and `rmdir` (for directories)
/// operations with a single system call.
///
/// For directories, they must be empty to be removed successfully.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to the null-terminated path string
///
/// # Returns
///
/// * `0` on success
/// * `usize::MAX` on error (file/directory not found, permission denied, directory not empty, etc.)
pub fn sys_vfs_remove(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let path_ptr = trapframe.get_arg(0);

    // Increment PC to avoid infinite loop if remove fails
    trapframe.increment_pc_next(&task);

    let path = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        Ok(s) => s,
        Err(_) => return usize::MAX,
    };

    // Resolve absolute path
    let absolute_path = match to_absolute_path_v2(&task, &path) {
        Ok(path) => path,
        Err(_) => return usize::MAX,
    };

    // Get VFS manager instance
    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return usize::MAX, // VFS not initialized
    };

    // Try to resolve the path to check if it exists
    match vfs.resolve_path(&absolute_path) {
        Ok(_) => {
            // Path exists, attempt to remove it using unified VFS remove method
            match vfs.remove(&absolute_path) {
                Ok(_) => 0,
                Err(_) => usize::MAX,
            }
        }
        Err(_) => usize::MAX, // Path not found
    }
}

/// VfsRemoveWithStatus(path, flags): flags 0 unlinks a non-directory entry;
/// flags 1 removes an empty directory. Errors are returned as negative errno.
pub fn sys_vfs_remove_with_status(tf: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let (path_ptr, flags) = (tf.get_arg(0), tf.get_arg(1));
    tf.increment_pc_next(&task);
    if flags > 1 {
        return (-(scarlet_abi::ERRNO_EINVAL as isize)) as usize;
    }
    let path = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(error) => return pathname_errno(error),
    };
    let Some(vfs) = task.get_vfs() else {
        return (-(scarlet_abi::ERRNO_EIO as isize)) as usize;
    };
    match vfs.remove_with_kind(&path, flags == 1) {
        Ok(()) => 0,
        Err(error) => fs_errno(error),
    }
}

/// Create a symbolic link (VfsCreateSymlink)
///
/// This system call creates a symbolic link at the specified path pointing to the target.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to symlink path (where to create the symlink)
/// * `trapframe.get_arg(1)` - Pointer to target path (what the symlink points to)
///
/// # Returns
///
/// * `0` on success
/// * `usize::MAX` on error (path already exists, permission denied, etc.)
pub fn sys_vfs_create_symlink(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let symlink_path_ptr = trapframe.get_arg(0);
    let target_path_ptr = trapframe.get_arg(1);

    trapframe.increment_pc_next(&task);

    let symlink_path_str =
        match parse_c_string_from_userspace(&task, symlink_path_ptr, MAX_PATH_LENGTH) {
            Ok(s) => match to_absolute_path_v2(&task, &s) {
                Ok(abs_path) => abs_path,
                Err(_) => return usize::MAX,
            },
            Err(_) => return usize::MAX,
        };

    let target_path_str =
        match parse_c_string_from_userspace(&task, target_path_ptr, MAX_PATH_LENGTH) {
            Ok(s) => s,
            Err(_) => return usize::MAX,
        };

    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return usize::MAX, // VFS not initialized
    };

    match vfs.create_symlink(&symlink_path_str, &target_path_str) {
        Ok(_) => 0,
        Err(_) => usize::MAX, // -1
    }
}

/// Read symbolic link target (VfsReadlink)
///
/// This system call reads the target of a symbolic link.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to symlink path
/// * `trapframe.get_arg(1)` - Pointer to buffer to store target path
/// * `trapframe.get_arg(2)` - Buffer size
///
/// # Returns
///
/// * Number of bytes written to buffer on success
/// * `usize::MAX` on error (not a symlink, permission denied, etc.)
pub fn sys_vfs_readlink(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let symlink_path_ptr = trapframe.get_arg(0);
    let buffer_ptr = trapframe.get_arg(1);
    let buffer_size = trapframe.get_arg(2);

    trapframe.increment_pc_next(&task);

    let symlink_path_str =
        match parse_c_string_from_userspace(&task, symlink_path_ptr, MAX_PATH_LENGTH) {
            Ok(s) => match to_absolute_path_v2(&task, &s) {
                Ok(abs_path) => abs_path,
                Err(_) => return usize::MAX,
            },
            Err(_) => return usize::MAX,
        };

    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return usize::MAX, // VFS not initialized
    };

    // Open the symlink entry with no_follow to avoid following the link
    let options = crate::fs::vfs_v2::PathResolutionOptions::no_follow();
    let entry = match vfs.resolve_path_with_options(&symlink_path_str, &options) {
        Ok((entry, _)) => entry,
        Err(_) => return usize::MAX, // Path not found or error
    };

    // Check if it's actually a symlink
    let node = entry.node();
    let is_symlink = match node.is_symlink() {
        Ok(is_link) => is_link,
        Err(_) => return usize::MAX, // Error checking file type
    };

    if !is_symlink {
        return usize::MAX; // Not a symlink
    }

    // Read the symlink target
    let target = match node.read_link() {
        Ok(target) => target,
        Err(_) => return usize::MAX, // Error reading symlink
    };

    let target_bytes = target.as_bytes();
    let bytes_to_copy = core::cmp::min(target_bytes.len(), buffer_size);

    if copy_to_user(&task, buffer_ptr, &target_bytes[..bytes_to_copy]).is_err() {
        return usize::MAX;
    }

    bytes_to_copy
}

/// Get current working directory path (VfsGetCwdPath)
///
/// This system call writes the calling task's current working directory as a UTF-8 path
/// into the provided user buffer.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to buffer to store path
/// * `trapframe.get_arg(1)` - Buffer size
///
/// # Returns
///
/// * Number of bytes written to buffer on success
/// * `usize::MAX` on error
pub fn sys_vfs_get_cwd_path(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let buffer_ptr = trapframe.get_arg(0);
    let buffer_size = trapframe.get_arg(1);

    trapframe.increment_pc_next(&task);

    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return usize::MAX,
    };

    let cwd = vfs.get_cwd_path();
    let cwd_bytes = cwd.as_bytes();
    let bytes_to_copy = core::cmp::min(cwd_bytes.len(), buffer_size);

    if copy_to_user(&task, buffer_ptr, &cwd_bytes[..bytes_to_copy]).is_err() {
        return usize::MAX;
    }

    bytes_to_copy
}

// Use VfsManager-based path normalization function
fn to_absolute_path_v2(task: &crate::task::Task, path: &str) -> Result<String, ()> {
    if path.starts_with('/') {
        Ok(path.to_string())
    } else {
        let vfs = task.vfs.read().clone().ok_or(())?;
        Ok(vfs.resolve_path_to_absolute(path))
    }
}

/// Rename or move a file or directory (VfsRename)
///
/// This system call renames or moves the file at `old_path` to `new_path`.
///
/// # Arguments
///
/// * `trapframe.get_arg(0)` - Pointer to the null-terminated old path string
/// * `trapframe.get_arg(1)` - Pointer to the null-terminated new path string
///
/// # Returns
///
/// * `0` on success
/// * `usize::MAX` on error
pub fn sys_vfs_rename(trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let old_path_ptr = trapframe.get_arg(0);
    let new_path_ptr = trapframe.get_arg(1);

    trapframe.increment_pc_next(&task);

    let old_path = match parse_c_string_from_userspace(&task, old_path_ptr, MAX_PATH_LENGTH) {
        Ok(s) => match to_absolute_path_v2(&task, &s) {
            Ok(abs) => abs,
            Err(_) => return usize::MAX,
        },
        Err(_) => return usize::MAX,
    };

    let new_path = match parse_c_string_from_userspace(&task, new_path_ptr, MAX_PATH_LENGTH) {
        Ok(s) => match to_absolute_path_v2(&task, &s) {
            Ok(abs) => abs,
            Err(_) => return usize::MAX,
        },
        Err(_) => return usize::MAX,
    };

    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return usize::MAX,
    };

    match vfs.rename(&old_path, &new_path) {
        Ok(()) => 0,
        Err(_) => usize::MAX,
    }
}

/// Errno-returning rename. Unknown flags are rejected before touching either
/// pathname, allowing callers to probe this additive operation without mutation.
/// The legacy `VfsRename` operation above retains its existing -1 contract.
pub fn sys_vfs_rename_with_status(tf: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let (old_ptr, new_ptr, flags) = (tf.get_arg(0), tf.get_arg(1), tf.get_arg(2));
    tf.increment_pc_next(&task);
    if flags & !scarlet_abi::fs::VFS_RENAME_NOREPLACE != 0 {
        return (-(scarlet_abi::ERRNO_EINVAL as isize)) as usize;
    }
    let old_path = match parse_c_string_from_userspace(&task, old_ptr, MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(error) => return pathname_errno(error),
    };
    let new_path = match parse_c_string_from_userspace(&task, new_ptr, MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(error) => return pathname_errno(error),
    };
    let Some(vfs) = task.get_vfs() else {
        return (-(scarlet_abi::ERRNO_EIO as isize)) as usize;
    };
    rename_paths_with_status(&vfs, &old_path, &new_path, flags)
}

pub(crate) fn rename_paths_with_status(
    vfs: &VfsManager,
    old_path: &str,
    new_path: &str,
    flags: usize,
) -> usize {
    if flags & !scarlet_abi::fs::VFS_RENAME_NOREPLACE != 0 {
        return (-(scarlet_abi::ERRNO_EINVAL as isize)) as usize;
    }
    match vfs.rename_with_no_replace(
        old_path,
        new_path,
        flags & scarlet_abi::fs::VFS_RENAME_NOREPLACE != 0,
    ) {
        Ok(()) => 0,
        Err(error) => fs_errno(error),
    }
}
