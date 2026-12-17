//! The file system component of a unikernel (`unikernel-fs`).
//!
//! The root is a file system in memory. An image brings its files as a cpio
//! archive, either the initramfs the boot loader passes or one the BSP links in
//! and hands to [`unpack_cpio`], or on a block device: the boot command line's
//! `mount=` or the BSP ([`mount_block_device`](super::mount_block_device))
//! mounts one with a file system the image selected.

use alloc::string::String;
use alloc::sync::Arc;

use crate::fs::vfs_v2::manager::{VfsManager, init_global_vfs_manager};
use crate::fs::{FileSystemErrorKind, FileType};
use crate::task::Task;
use crate::vm::vmem::MemoryArea;

/// Linux `O_WRONLY`, which the VFS open flags follow.
const O_WRONLY: u32 = 0o1;

/// Give the application an empty root in memory and unpack the boot
/// initramfs into it.
pub(super) fn init(application: &Task, initramfs: Option<MemoryArea>) {
    let manager = init_global_vfs_manager();
    // `mount(2)` creates a file system by its driver's name.
    let drivers = crate::fs::get_fs_driver_manager();
    drivers.register_driver(alloc::boxed::Box::new(
        crate::fs::vfs_v2::drivers::tmpfs::TmpFSDriver,
    ));
    // The file systems on a device the image selected (`unikernel-ext2`, ...).
    #[cfg(fs_ext2)]
    drivers.register_driver(alloc::boxed::Box::new(
        crate::fs::vfs_v2::drivers::ext2::Ext2Driver,
    ));
    #[cfg(fs_fat32)]
    drivers.register_driver(alloc::boxed::Box::new(
        crate::fs::vfs_v2::drivers::fat32::Fat32Driver,
    ));
    application.set_vfs(manager.clone());
    manager
        .set_cwd_by_path("/")
        .expect("the root directory exists");
    if let Some(area) = initramfs {
        // SAFETY: The boot protocol reserved this range and the kernel keeps
        // it mapped (`kernel_vm_init`).
        let archive = unsafe { core::slice::from_raw_parts(area.start as *const u8, area.size()) };
        match unpack(&manager, archive) {
            Ok(count) => crate::println!("[unikernel] initramfs: {} entries", count),
            Err(error) => crate::println!("[unikernel] initramfs: {}", error),
        }
    }
}

/// Mount the `fstype` file system on the block device `device` at `target`.
pub(super) fn mount_block_device(
    device: &str,
    fstype: &str,
    target: &str,
) -> Result<(), crate::fs::FileSystemError> {
    use crate::fs::FileSystemError;

    let manager = crate::fs::vfs_v2::manager::get_global_vfs_manager_safe().ok_or_else(|| {
        FileSystemError::new(
            FileSystemErrorKind::NotSupported,
            "the file system component has not started",
        )
    })?;
    let block_device = crate::device::manager::DeviceManager::get_manager()
        .get_device_by_name(device)
        .and_then(|device| device.into_block_device())
        .ok_or_else(|| {
            FileSystemError::new(FileSystemErrorKind::DeviceError, "no such block device")
        })?;
    // Only the drivers this image links are registered.
    let filesystem =
        crate::fs::get_fs_driver_manager().create_from_block(fstype, block_device, 512)?;
    match manager.create_dir(target) {
        Ok(()) => {}
        Err(error) if error.kind == FileSystemErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    manager.mount(filesystem, target, 0)
}

/// Mount what the boot command line names: `mount=<device>:<type>:<path>`,
/// for example `mount=vblk0:ext2:/data`, once the BSP has probed the devices.
pub(super) fn mount_from_cmdline(cmdline: &str) {
    for word in cmdline.split_whitespace() {
        if word == "--" {
            break;
        }
        let Some(spec) = word.strip_prefix("mount=") else {
            continue;
        };
        let mut parts = spec.splitn(3, ':');
        let (Some(device), Some(fstype), Some(target)) = (parts.next(), parts.next(), parts.next())
        else {
            crate::println!(
                "[unikernel] mount={}: expected <device>:<type>:<path>",
                spec
            );
            continue;
        };
        match mount_block_device(device, fstype, target) {
            Ok(()) => crate::println!("[unikernel] mounted {} ({}) at {}", device, fstype, target),
            Err(error) => crate::println!(
                "[unikernel] mount {} ({}) at {}: {}",
                device,
                fstype,
                target,
                error.message
            ),
        }
    }
}

/// Unpack a cpio archive ("newc" format) into the root file system.
///
/// Returns the number of entries created. Directories an entry needs are
/// created; an entry that already exists as a directory is kept.
pub fn unpack_cpio(archive: &[u8]) -> Result<usize, &'static str> {
    let manager = crate::fs::vfs_v2::manager::get_global_vfs_manager_safe()
        .ok_or("the file system component has not started")?;
    unpack(&manager, archive)
}

const HEADER_SIZE: usize = 110;
const MODE_TYPE: u32 = 0o170000;
const MODE_DIRECTORY: u32 = 0o040000;
const MODE_REGULAR: u32 = 0o100000;
const MODE_SYMLINK: u32 = 0o120000;

fn field(header: &[u8], index: usize) -> Result<u32, &'static str> {
    let text = &header[6 + index * 8..14 + index * 8];
    let text = core::str::from_utf8(text).map_err(|_| "cpio: malformed header")?;
    u32::from_str_radix(text, 16).map_err(|_| "cpio: malformed header")
}

fn unpack(manager: &Arc<VfsManager>, archive: &[u8]) -> Result<usize, &'static str> {
    let mut offset = 0;
    let mut count = 0;
    loop {
        let header = archive
            .get(offset..offset + HEADER_SIZE)
            .ok_or("cpio: truncated archive")?;
        if &header[..6] != b"070701" && &header[..6] != b"070702" {
            return Err("cpio: not a newc archive");
        }
        let mode = field(header, 1)?;
        let file_size = field(header, 6)? as usize;
        let name_size = field(header, 11)? as usize;
        let name_start = offset + HEADER_SIZE;
        let data_start = (name_start + name_size + 3) & !3;
        let name = archive
            .get(name_start..(name_start + name_size).saturating_sub(1))
            .ok_or("cpio: truncated archive")?;
        let data = archive
            .get(data_start..data_start + file_size)
            .ok_or("cpio: truncated archive")?;
        offset = (data_start + file_size + 3) & !3;
        if name == b"TRAILER!!!" {
            return Ok(count);
        }
        let name = core::str::from_utf8(name).map_err(|_| "cpio: a name is not UTF-8")?;
        let name = name.trim_start_matches("./").trim_matches('/');
        if name.is_empty() || name == "." {
            continue;
        }
        let mut path = String::from("/");
        path.push_str(name);
        if let Some((parent, _)) = path.rsplit_once('/') {
            create_directories(manager, parent)?;
        }
        match mode & MODE_TYPE {
            MODE_DIRECTORY => create_directories(manager, &path)?,
            MODE_REGULAR => {
                manager
                    .create_file_with_mode(&path, FileType::RegularFile, mode & 0o7777)
                    .map_err(|_| "cpio: cannot create a file")?;
                write_file(manager, &path, data)?;
            }
            MODE_SYMLINK => {
                let target = core::str::from_utf8(data).map_err(|_| "cpio: a link is not UTF-8")?;
                manager
                    .create_symlink(&path, target)
                    .map_err(|_| "cpio: cannot create a symbolic link")?;
            }
            // Devices, sockets and pipes have nothing behind them here.
            _ => continue,
        }
        count += 1;
    }
}

fn create_directories(manager: &Arc<VfsManager>, path: &str) -> Result<(), &'static str> {
    let mut prefix = String::new();
    for component in path.split('/').filter(|component| !component.is_empty()) {
        prefix.push('/');
        prefix.push_str(component);
        match manager.create_dir(&prefix) {
            Ok(()) => {}
            Err(error) if error.kind == FileSystemErrorKind::AlreadyExists => {}
            Err(_) => return Err("cpio: cannot create a directory"),
        }
    }
    Ok(())
}

fn write_file(manager: &Arc<VfsManager>, path: &str, mut data: &[u8]) -> Result<(), &'static str> {
    let file = manager
        .open(path, O_WRONLY)
        .map_err(|_| "cpio: cannot open a file")?;
    let stream = file.as_stream().ok_or("cpio: cannot write a file")?;
    while !data.is_empty() {
        match stream.write(data) {
            Ok(written) if written > 0 => data = &data[written..],
            _ => return Err("cpio: cannot write a file"),
        }
    }
    Ok(())
}
