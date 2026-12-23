use crate::random::fill_fallback_random as fill_pseudo_random;
use crate::sync::{IrqRwSpinLock, Once};
use crate::{
    abi::linux::generic::LinuxAbi,
    arch::Trapframe,
    device::manager::DeviceManager,
    executor::TransparentExecutor,
    fs::{DirectoryEntry, FileType, SeekFrom},
    library::std::string::{
        cstring_to_string, parse_c_string_from_userspace, parse_string_array_from_userspace,
    },
    object::capability::StreamError,
    sched::scheduler::get_task_by_id,
    task::mytask,
};
use alloc::{
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicU32, Ordering};

use super::errno;

static NEXT_EPOLL_HANDLE_ID: AtomicU32 = AtomicU32::new(1);
static EPOLL_INTERESTS: Once<IrqRwSpinLock<Vec<EpollInterest>>> = Once::new();

const NSEC_PER_SEC_I64: i64 = 1_000_000_000;
// Enable only while tracing Mozc's Linux IPC compatibility path.
const MOZC_IPC_TRACE_ENABLED: bool = false;

#[repr(C)]
struct LinuxTimespec {
    tv_sec: i64,
    tv_nsec: i64,
}

fn linux_timespec_timeout_ns(timespec: &LinuxTimespec) -> Result<u64, usize> {
    if timespec.tv_sec < 0 || timespec.tv_nsec < 0 || timespec.tv_nsec >= NSEC_PER_SEC_I64 {
        return Err(errno::EINVAL);
    }

    Ok((timespec.tv_sec as u128)
        .saturating_mul(NSEC_PER_SEC_I64 as u128)
        .saturating_add(timespec.tv_nsec as u128)
        .min(u64::MAX as u128) as u64)
}

fn read_linux_timespec_timeout_ns(
    task: &crate::task::Task,
    userspace_address: usize,
) -> Result<u64, usize> {
    let mut bytes = [0u8; core::mem::size_of::<LinuxTimespec>()];
    if copy_from_user_pagewise(&mut bytes, userspace_address, task) != bytes.len() {
        return Err(errno::EFAULT);
    }
    let timespec = unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const LinuxTimespec) };
    linux_timespec_timeout_ns(&timespec)
}

fn mozc_ipc_path(file: &dyn crate::object::capability::FileObject) -> Option<&str> {
    let vfs_file = file
        .as_any()
        .downcast_ref::<crate::fs::vfs_v2::core::VfsFileObject>()?;
    let path = vfs_file.get_original_path();
    if path.contains(".session.ipc") || path.contains(".server.lock") {
        Some(path)
    } else {
        None
    }
}

fn is_mozc_server_task(task: &crate::task::Task) -> bool {
    let matches_name = |name: &str| {
        name.ends_with("/mozc_server")
            || name.ends_with("/mozc-server")
            || name == "mozc_server"
            || name == "mozc-server"
    };
    task.executable_path()
        .is_some_and(|path| matches_name(&path))
        || matches_name(&task.name.read())
}

fn log_mozc_ipc_file(file: &dyn crate::object::capability::FileObject, op: &str, n: usize) {
    if !MOZC_IPC_TRACE_ENABLED {
        return;
    }
    let Some(path) = mozc_ipc_path(file) else {
        return;
    };
    let size = file.metadata().ok().map(|meta| meta.size);
    crate::println!(
        "[linux mozc-ipc] {} path='{}' n={} size={:?}",
        op,
        path,
        n,
        size
    );
}

const EPOLL_HANDLE_BASE: u32 = 0x3000_0000;
const EPOLLIN: u32 = 0x0001;
const EPOLLPRI: u32 = 0x0002;
const EPOLLOUT: u32 = 0x0004;
const EPOLLWAKEUP: u32 = 1 << 29;
const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;
const EPOLL_CTL_ADD: i32 = 1;
const EPOLL_CTL_DEL: i32 = 2;
const EPOLL_CTL_MOD: i32 = 3;
const EPOLL_EVENT_DATA_OFFSET: usize = 8;
const EPOLL_EVENT_SIZE: usize = 16;

#[derive(Clone)]
struct EpollInterest {
    epoll_handle: u32,
    fd: i32,
    watched_handle: u32,
    /// The watched object itself. A closed descriptor's number and handle
    /// can both come back for another object, which must not inherit this
    /// registration, as on Linux, where closing the file ends it.
    watched_object: usize,
    events: u32,
    data: u64,
    subscriptions: Option<Vec<crate::sync::readiness::ReadinessRegistration>>,
    delivery: alloc::sync::Arc<crate::sync::IrqSpinLock<EpollDelivery>>,
    // Until device wake sources are available, hold this throughout the
    // registration, including sleep and event processing, rather than risk
    // suspending before an event can be delivered.
    inhibitor: Option<alloc::sync::Arc<crate::system_power::wake::Inhibitor>>,
}

/// Shared by duplicates, forked fd tables and surviving exec descriptors.
/// Dropping the last epoll owner unregisters interests and releases inhibitors.
pub(super) struct EpollLifetime {
    handle: u32,
    waker: alloc::sync::Arc<crate::sync::Waker>,
}
impl EpollLifetime {
    pub(super) fn new(handle: u32) -> Self {
        Self {
            handle,
            waker: alloc::sync::Arc::new(crate::sync::Waker::new_interruptible("epoll")),
        }
    }
}
impl Drop for EpollLifetime {
    fn drop(&mut self) {
        epoll_interests()
            .write()
            .retain(|interest| interest.epoll_handle != self.handle);
    }
}

struct EpollDelivery {
    active: bool,
    armed: bool,
    initial: bool,
    last_ready: u32,
    generations: Vec<u64>,
}
impl EpollDelivery {
    fn new() -> Self {
        Self {
            active: true,
            armed: true,
            initial: true,
            last_ready: 0,
            generations: Vec::new(),
        }
    }
    fn pending(&mut self, events: u32, ready: u32, generations: &[u64]) -> u32 {
        self.last_ready &= ready;
        if !self.active || !self.armed {
            return 0;
        }
        if events & EPOLLET != 0
            && !self.initial
            && self.generations == generations
            && ready & !self.last_ready == 0
        {
            return 0;
        }
        ready
    }
    fn delivered(&mut self, events: u32, ready: u32, generations: Vec<u64>) {
        self.initial = false;
        self.last_ready = ready;
        self.generations = generations;
        if events & EPOLLONESHOT != 0 {
            self.armed = false;
        }
    }
}

impl EpollInterest {
    /// Whether this registration outlived what it watched: the object is
    /// gone, or another one now has its descriptor and handle.
    fn is_stale(&self, task: &crate::task::Task) -> bool {
        self.subscriptions
            .as_ref()
            .is_some_and(|registrations| registrations.iter().any(|r| r.source_closed()))
            || watched_identity(task, self.watched_handle) != self.watched_object
    }
    fn generations(&self) -> Vec<u64> {
        self.subscriptions
            .as_ref()
            .map(|registrations| {
                registrations
                    .iter()
                    .map(|registration| registration.generation())
                    .collect()
            })
            .unwrap_or_default()
    }
    fn pending(&self, ready: u32) -> u32 {
        self.delivery
            .lock()
            .pending(self.events, ready, &self.generations())
    }
}

/// What `watched_object` records for `handle` in `task`: the object's
/// address, or for an epoll its registry handle, which is never reused.
fn watched_identity(task: &crate::task::Task, handle: u32) -> usize {
    if is_epoll_handle(handle) {
        return handle as usize;
    }
    task.handle_table
        .get(handle)
        .and_then(|object| {
            object.as_selectable().map(|selectable| {
                selectable as *const dyn crate::object::capability::Selectable as *const () as usize
            })
        })
        .unwrap_or(0)
}

fn epoll_interests() -> &'static IrqRwSpinLock<Vec<EpollInterest>> {
    EPOLL_INTERESTS.call_once(|| IrqRwSpinLock::new(Vec::new()))
}

pub(super) fn is_epoll_handle(handle: u32) -> bool {
    (handle & 0xf000_0000) == EPOLL_HANDLE_BASE
}

// Epoll instances currently live in the ABI registry, not the kernel object
// table. Duplicates must retain their registry identity instead of attempting
// HandleTable::clone_for_dup (which would report EBADF).
fn duplicate_epoll_fd(abi: &mut LinuxAbi, fd: usize, minimum: usize, cloexec: bool) -> usize {
    let Some(handle) = abi.get_handle(fd) else {
        return errno::to_result(errno::EBADF);
    };
    if minimum >= super::MAX_FDS {
        return errno::to_result(errno::EINVAL);
    }
    let status = abi.get_file_status_flags(fd).unwrap_or(0);
    for candidate in minimum..super::MAX_FDS {
        // allocate_specific_fd holds the shared fd-table lock. Another thread
        // taking this slot simply makes us try the next one.
        if abi.allocate_specific_fd(candidate, handle).is_ok() {
            let _ = abi.set_file_status_flags(candidate, status);
            let _ = abi.set_fd_flags(candidate, if cloexec { FD_CLOEXEC } else { 0 });
            return candidate;
        }
    }
    errno::to_result(errno::EMFILE)
}

fn read_linux_epoll_event(task: &crate::task::Task, event_ptr: usize) -> Option<(u32, u64)> {
    if event_ptr == 0 {
        return None;
    }
    let mut buf = [0u8; EPOLL_EVENT_SIZE];
    if copy_from_user_pagewise(&mut buf, event_ptr, task) != EPOLL_EVENT_SIZE {
        return None;
    }
    let events = u32::from_ne_bytes(buf[0..4].try_into().ok()?);
    let data = u64::from_ne_bytes(
        buf[EPOLL_EVENT_DATA_OFFSET..EPOLL_EVENT_DATA_OFFSET + 8]
            .try_into()
            .ok()?,
    );
    Some((events, data))
}

fn epoll_event_output(
    mapping: &crate::vm::manager::MappingTransaction<'_>,
    event_ptr: usize,
    index: usize,
) -> Option<(usize, usize, usize)> {
    let address = event_ptr.checked_add(index.checked_mul(EPOLL_EVENT_SIZE)?)?;
    address.checked_add(EPOLL_EVENT_SIZE - 1)?;
    let page_left = crate::environment::PAGE_SIZE - (address & (crate::environment::PAGE_SIZE - 1));
    let first_len = page_left.min(EPOLL_EVENT_SIZE);
    let first = mapping.write_alias(address)?;
    let second = if first_len < EPOLL_EVENT_SIZE {
        mapping.write_alias(address + first_len)?
    } else {
        0
    };
    Some((first, first_len, second))
}

/// The caller retains the VM transaction that resolved the output pages.
unsafe fn write_linux_epoll_event(output: (usize, usize, usize), events: u32, data: u64) {
    let mut buf = [0u8; EPOLL_EVENT_SIZE];
    buf[0..4].copy_from_slice(&events.to_ne_bytes());
    buf[EPOLL_EVENT_DATA_OFFSET..EPOLL_EVENT_DATA_OFFSET + 8].copy_from_slice(&data.to_ne_bytes());
    let (first, first_len, second) = output;
    unsafe {
        core::ptr::copy_nonoverlapping(buf.as_ptr(), first as *mut u8, first_len);
        if first_len < EPOLL_EVENT_SIZE {
            core::ptr::copy_nonoverlapping(
                buf[first_len..].as_ptr(),
                second as *mut u8,
                EPOLL_EVENT_SIZE - first_len,
            );
        }
    }
}

fn acknowledge_linux_ready(task: &crate::task::Task, handle: u32, events: u32) {
    if events & (EPOLLIN | EPOLLOUT | EPOLLPRI) == 0 {
        return;
    }
    if let Some(object) = task.handle_table.get(handle)
        && let Some(selectable) = object.as_selectable()
    {
        selectable.acknowledge_ready(crate::object::capability::selectable::ReadySet {
            read: events & EPOLLIN != 0,
            write: events & EPOLLOUT != 0,
            except: events & EPOLLPRI != 0,
        });
    }
}

fn epoll_ready_events(abi: &LinuxAbi, task: &crate::task::Task, interest: &EpollInterest) -> u32 {
    let Some(handle) = abi.get_handle(interest.fd as usize) else {
        return 0;
    };
    if handle != interest.watched_handle || interest.is_stale(task) {
        return 0;
    }
    if is_epoll_handle(handle) {
        if interest.events & EPOLLIN == 0 {
            return 0;
        }
        // Walk on the heap rather than recursing on the kernel stack. An
        // epoll FD is readable when its own ready list is nonempty. Release
        // the registry lock before consulting any watched kernel object.
        let mut pending = vec![(handle, Vec::<EpollInterest>::new())];
        let mut visited = Vec::new();
        while let Some((handle, path)) = pending.pop() {
            if visited.contains(&handle) {
                continue;
            }
            visited.push(handle);
            let children: Vec<_> = epoll_interests()
                .read()
                .iter()
                .filter(|child| child.epoll_handle == handle)
                .cloned()
                .collect();
            for child in children {
                if abi.get_handle(child.fd as usize) != Some(child.watched_handle)
                    || child.is_stale(task)
                {
                    continue;
                }
                if is_epoll_handle(child.watched_handle) {
                    if child.events & EPOLLIN != 0 {
                        let state = child.delivery.lock();
                        if state.active && state.armed {
                            let mut branch = path.clone();
                            branch.push(child.clone());
                            pending.push((child.watched_handle, branch));
                        }
                    }
                } else if child.pending(epoll_ready_events(abi, task, &child)) != 0 {
                    if path.iter().all(|ancestor| ancestor.pending(EPOLLIN) != 0) {
                        return EPOLLIN;
                    }
                }
            }
        }
        return 0;
    }
    let Some(kobj) = task.handle_table.get(handle) else {
        return 0;
    };

    let mut ready = 0u32;
    let want_read = (interest.events & EPOLLIN) != 0;
    let want_write = (interest.events & EPOLLOUT) != 0;
    let want_except = (interest.events & EPOLLPRI) != 0;

    if let Some(sel) = kobj.as_selectable() {
        if sel.is_hung_up() {
            ready |= 0x10;
        }
        let rs = sel.current_ready(crate::object::capability::selectable::ReadyInterest {
            read: want_read,
            write: want_write,
            except: want_except,
        });
        if want_read && rs.read {
            ready |= EPOLLIN;
        }
        if want_write && rs.write {
            ready |= EPOLLOUT;
        }
        if want_except && rs.except {
            ready |= EPOLLPRI;
        }
    } else {
        if want_read {
            ready |= EPOLLIN;
        }
        if want_write {
            ready |= EPOLLOUT;
        }
    }

    ready
}

/// Copy bytes into a userspace range.
/// Returns the number of bytes copied before the first inaccessible page.
fn copy_to_user_pagewise(dst_user_vaddr: usize, src: &[u8], task: &crate::task::Task) -> usize {
    let src_len = src.len();
    if src_len == 0 {
        return 0;
    }
    #[cfg(feature = "unikernel")]
    if task.uses_direct_kernel_buffers() {
        if dst_user_vaddr == 0 || dst_user_vaddr.checked_add(src_len).is_none() {
            return 0;
        }
        // SAFETY: In direct-call unikernel mode the application shares the
        // kernel address space; callers provide a valid destination range.
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), dst_user_vaddr as *mut u8, src_len);
        }
        return src_len;
    }
    let vm_manager = &task.vm_manager;
    let mut copied = 0usize;
    let mut cur_user = dst_user_vaddr;
    while copied < src_len {
        let page_off = cur_user & (crate::environment::PAGE_SIZE - 1);
        let chunk = core::cmp::min(crate::environment::PAGE_SIZE - page_off, src_len - copied);
        match vm_manager.translate_to_kva_for_write(cur_user) {
            Some(kva) => unsafe {
                core::ptr::copy_nonoverlapping(
                    src.as_ptr().wrapping_add(copied),
                    kva as *mut u8,
                    chunk,
                );
            },
            None => break,
        }
        copied += chunk;
        cur_user += chunk;
    }
    copied
}

/// Copy bytes from a userspace virtual address range into a kernel buffer,
/// resolving each page independently via `translate_to_kva`.
///
/// Returns the number of bytes actually copied.
fn copy_from_user_pagewise(
    dst: &mut [u8],
    src_user_vaddr: usize,
    task: &crate::task::Task,
) -> usize {
    let dst_len = dst.len();
    if dst_len == 0 {
        return 0;
    }
    #[cfg(feature = "unikernel")]
    if task.uses_direct_kernel_buffers() {
        if src_user_vaddr == 0 || src_user_vaddr.checked_add(dst_len).is_none() {
            return 0;
        }
        // SAFETY: In direct-call unikernel mode the application shares the
        // kernel address space; callers provide a valid source range.
        unsafe {
            core::ptr::copy_nonoverlapping(src_user_vaddr as *const u8, dst.as_mut_ptr(), dst_len);
        }
        return dst_len;
    }
    let vm_manager = &task.vm_manager;
    let mut copied = 0usize;
    let mut cur_user = src_user_vaddr;
    while copied < dst_len {
        let page_off = cur_user & (crate::environment::PAGE_SIZE - 1);
        let chunk = core::cmp::min(crate::environment::PAGE_SIZE - page_off, dst_len - copied);
        match vm_manager
            .translate_to_phys_with_access(
                cur_user,
                crate::object::capability::memory_mapping::AccessOp::Load,
            )
            .map(crate::vm::addr::phys_to_virt)
        {
            Some(kva) => unsafe {
                core::ptr::copy_nonoverlapping(
                    kva as *const u8,
                    dst.as_mut_ptr().wrapping_add(copied),
                    chunk,
                );
            },
            None => break,
        }
        copied += chunk;
        cur_user += chunk;
    }
    copied
}

fn remap_shm_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("/dev/shm/") {
        alloc::format!("/tmp/{}", rest)
    } else if path == "/dev/shm" || path == "/dev/shm/" {
        "/tmp".to_string()
    } else {
        path.to_string()
    }
}

fn is_wl_shm_path(path: &str) -> bool {
    path.starts_with("/tmp/wl_shm-")
}

/// Linux stat structure
/// Matches asm-generic struct stat layout used by musl on 64-bit.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct LinuxStat {
    pub st_dev: u64,        // Device ID of device containing file
    pub st_ino: u64,        // Inode number
    pub st_mode: u32,       // File type and mode
    pub st_nlink: u32,      // Number of hard links
    pub st_uid: u32,        // User ID of owner
    pub st_gid: u32,        // Group ID of owner
    pub st_rdev: u64,       // Device ID (if special file)
    pub __pad1: u64,        // Padding for alignment
    pub st_size: i64,       // Total size, in bytes
    pub st_blksize: i32,    // Block size for filesystem I/O
    pub __pad2: i32,        // Padding for alignment
    pub st_blocks: i64,     // Number of 512B blocks allocated
    pub st_atime: i64,      // Time of last access (seconds)
    pub st_atime_nsec: u64, // Time of last access (nanoseconds)
    pub st_mtime: i64,      // Time of last modification (seconds)
    pub st_mtime_nsec: u64, // Time of last modification (nanoseconds)
    pub st_ctime: i64,      // Time of last status change (seconds)
    pub st_ctime_nsec: u64, // Time of last status change (nanoseconds)
    pub __unused4: u32,     // Reserved
    pub __unused5: u32,     // Reserved
}

const _: [(); 128] = [(); core::mem::size_of::<LinuxStat>()];

/// Linux `statfs` structure for the 64-bit asm-generic ABI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
struct LinuxStatFs {
    f_type: i64,
    f_bsize: i64,
    f_blocks: i64,
    f_bfree: i64,
    f_bavail: i64,
    f_files: i64,
    f_ffree: i64,
    f_fsid: [i32; 2],
    f_namelen: i64,
    f_frsize: i64,
    f_flags: i64,
    f_spare: [i64; 4],
}

impl LinuxStatFs {
    fn from_identity(name: &str, filesystem_id: u64, read_only: bool) -> Self {
        // FileSystemOperations does not expose capacity counters yet. Report a
        // stable compatibility capacity so Linux applications can perform
        // space checks without treating every Scarlet mount as inaccessible.
        const BLOCK_SIZE: i64 = 4096;
        const TOTAL_BLOCKS: i64 = 256 * 1024;
        const FREE_BLOCKS: i64 = 192 * 1024;
        const TOTAL_FILES: i64 = 1024 * 1024;
        const FREE_FILES: i64 = TOTAL_FILES - 4096;
        const ST_RDONLY: i64 = 1;

        let filesystem_type = match name {
            "ext2" => 0xef53,
            "cgroup2" => 0x6367_7270,
            "cpuset" => 0x27e0_eb,
            "fat32" => 0x4d44,
            "tmpfs_v2" | "devfs" => 0x0102_1994,
            "devpts" => 0x1cd1,
            name if name.contains("overlay") => 0x794c_7630,
            _ => 0x5343_524c,
        };

        Self {
            f_type: filesystem_type,
            f_bsize: BLOCK_SIZE,
            f_blocks: TOTAL_BLOCKS,
            f_bfree: FREE_BLOCKS,
            f_bavail: FREE_BLOCKS,
            f_files: TOTAL_FILES,
            f_ffree: FREE_FILES,
            f_fsid: [
                filesystem_id as u32 as i32,
                (filesystem_id >> 32) as u32 as i32,
            ],
            f_namelen: 255,
            f_frsize: BLOCK_SIZE,
            f_flags: if read_only { ST_RDONLY } else { 0 },
            f_spare: [0; 4],
        }
    }

    fn for_filesystem(
        filesystem: Option<&dyn crate::fs::vfs_v2::core::FileSystemOperations>,
    ) -> Self {
        match filesystem {
            Some(filesystem) => Self::from_identity(
                filesystem.name(),
                filesystem.fs_id().get(),
                filesystem.is_read_only(),
            ),
            None => Self::from_identity("anonymous", 0, false),
        }
    }
}

const _: [(); 120] = [(); core::mem::size_of::<LinuxStatFs>()];

/// Linux statx timestamp structure
#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
pub struct LinuxStatxTimestamp {
    pub tv_sec: i64,
    pub tv_nsec: u32,
    pub __reserved: i32,
}

/// Linux statx structure (matches Linux UAPI layout)
#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
pub struct LinuxStatx {
    pub stx_mask: u32,
    pub stx_blksize: u32,
    pub stx_attributes: u64,
    pub stx_nlink: u32,
    pub stx_uid: u32,
    pub stx_gid: u32,
    pub stx_mode: u16,
    pub __spare0: [u16; 1],
    pub stx_ino: u64,
    pub stx_size: u64,
    pub stx_blocks: u64,
    pub stx_attributes_mask: u64,
    pub stx_atime: LinuxStatxTimestamp,
    pub stx_btime: LinuxStatxTimestamp,
    pub stx_ctime: LinuxStatxTimestamp,
    pub stx_mtime: LinuxStatxTimestamp,
    pub stx_rdev_major: u32,
    pub stx_rdev_minor: u32,
    pub stx_dev_major: u32,
    pub stx_dev_minor: u32,
    pub stx_mnt_id: u64,
    pub stx_dio_mem_align: u32,
    pub stx_dio_offset_align: u32,
    pub stx_subvol: u64,
    pub stx_atomic_write_unit_min: u32,
    pub stx_atomic_write_unit_max: u32,
    pub stx_atomic_write_segments_max: u32,
    pub stx_dio_read_offset_align: u32,
    pub __spare3: [u64; 9],
}

// Linux file type constants for st_mode field
#[allow(dead_code)]
pub const S_IFMT: u32 = 0o170000; // Bit mask for the file type bit field
pub const S_IFSOCK: u32 = 0o140000; // Socket
pub const S_IFLNK: u32 = 0o120000; // Symbolic link
pub const S_IFREG: u32 = 0o100000; // Regular file
pub const S_IFBLK: u32 = 0o060000; // Block device
pub const S_IFDIR: u32 = 0o040000; // Directory
pub const S_IFCHR: u32 = 0o020000; // Character device
pub const S_IFIFO: u32 = 0o010000; // FIFO

// Linux permission constants
#[allow(dead_code)]
pub const S_IRWXU: u32 = 0o0700; // User (file owner) has read, write, and execute permission
pub const S_IRUSR: u32 = 0o0400; // User has read permission
pub const S_IWUSR: u32 = 0o0200; // User has write permission
pub const S_IXUSR: u32 = 0o0100; // User has execute permission
#[allow(dead_code)]
pub const S_IRWXG: u32 = 0o0070; // Group has read, write, and execute permission
pub const S_IRGRP: u32 = 0o0040; // Group has read permission
#[allow(dead_code)]
pub const S_IWGRP: u32 = 0o0020; // Group has write permission
pub const S_IXGRP: u32 = 0o0010; // Group has execute permission
#[allow(dead_code)]
pub const S_IRWXO: u32 = 0o0007; // Others have read, write, and execute permission
pub const S_IROTH: u32 = 0o0004; // Others have read permission
#[allow(dead_code)]
pub const S_IWOTH: u32 = 0o0002; // Others have write permission
pub const S_IXOTH: u32 = 0o0001; // Others have execute permission

// Linux statx mask bits
#[allow(dead_code)]
pub const STATX_TYPE: u32 = 0x00000001;
#[allow(dead_code)]
pub const STATX_MODE: u32 = 0x00000002;
#[allow(dead_code)]
pub const STATX_NLINK: u32 = 0x00000004;
#[allow(dead_code)]
pub const STATX_UID: u32 = 0x00000008;
#[allow(dead_code)]
pub const STATX_GID: u32 = 0x00000010;
#[allow(dead_code)]
pub const STATX_ATIME: u32 = 0x00000020;
#[allow(dead_code)]
pub const STATX_MTIME: u32 = 0x00000040;
#[allow(dead_code)]
pub const STATX_CTIME: u32 = 0x00000080;
#[allow(dead_code)]
pub const STATX_INO: u32 = 0x00000100;
#[allow(dead_code)]
pub const STATX_SIZE: u32 = 0x00000200;
#[allow(dead_code)]
pub const STATX_BLOCKS: u32 = 0x00000400;
pub const STATX_BASIC_STATS: u32 = 0x000007ff;
#[allow(dead_code)]
pub const STATX_BTIME: u32 = 0x00000800;

// Linux getrandom flags
#[allow(dead_code)]
pub const GRND_NONBLOCK: u32 = 0x0001;
#[allow(dead_code)]
pub const GRND_RANDOM: u32 = 0x0002;
#[allow(dead_code)]
pub const GRND_INSECURE: u32 = 0x0004;

// Linux fcntl command constants
pub const F_DUPFD: u32 = 0; // Duplicate file descriptor
pub const F_GETFD: u32 = 1; // Get file descriptor flags
pub const F_SETFD: u32 = 2; // Set file descriptor flags
pub const F_GETFL: u32 = 3; // Get file status flags
pub const F_SETFL: u32 = 4; // Set file status flags
pub const F_GETLK: u32 = 5; // Get record locking information
pub const F_SETLK: u32 = 6; // Set record lock (non-blocking)
pub const F_SETLKW: u32 = 7; // Set record lock (blocking)
pub const F_SETOWN: u32 = 8; // Set owner (process receiving SIGIO/SIGURG)
pub const F_GETOWN: u32 = 9; // Get owner (process receiving SIGIO/SIGURG)
pub const F_SETSIG: u32 = 10; // Set signal sent when I/O is possible
pub const F_GETSIG: u32 = 11; // Get signal sent when I/O is possible
pub const F_SETLEASE: u32 = 1024; // Set a lease
pub const F_GETLEASE: u32 = 1025; // Get current lease
pub const F_NOTIFY: u32 = 1026; // Request notifications on a directory
pub const F_DUPFD_CLOEXEC: u32 = 1030; // Duplicate with close-on-exec

// Linux file descriptor flags
pub const FD_CLOEXEC: u32 = 1; // Close-on-exec flag

// Linux open flags
#[allow(dead_code)]
pub const O_RDONLY: i32 = 0o0; // Read only
#[allow(dead_code)]
pub const O_WRONLY: i32 = 0o1; // Write only
#[allow(dead_code)]
pub const O_RDWR: i32 = 0o2; // Read and write
pub const O_CREAT: i32 = 0o100; // Create file if it doesn't exist
pub const O_EXCL: i32 = 0o200; // Fail if file exists (with O_CREAT)
#[allow(dead_code)]
pub const O_NOCTTY: i32 = 0o400; // Don't assign controlling terminal
pub const O_TRUNC: i32 = 0o1000; // Truncate file to zero length
pub const O_APPEND: i32 = 0o2000; // Append mode
#[allow(dead_code)]
pub const O_NONBLOCK: i32 = 0o4000; // Non-blocking mode
#[allow(dead_code)]
pub const O_DSYNC: i32 = 0o10000; // Data sync
#[allow(dead_code)]
pub const O_ASYNC: i32 = 0o20000; // Asynchronous I/O
#[allow(dead_code)]
#[cfg(not(target_arch = "aarch64"))]
pub const O_DIRECT: i32 = 0o40000; // Direct I/O
#[cfg(target_arch = "aarch64")]
#[allow(dead_code)]
pub const O_DIRECT: i32 = 0o200000;
#[allow(dead_code)]
#[cfg(not(target_arch = "aarch64"))]
pub const O_LARGEFILE: i32 = 0o100000; // Large file support
#[cfg(target_arch = "aarch64")]
#[allow(dead_code)]
pub const O_LARGEFILE: i32 = 0o400000;
#[cfg(not(target_arch = "aarch64"))]
pub const O_DIRECTORY: i32 = 0o200000; // Must be a directory
#[cfg(target_arch = "aarch64")]
pub const O_DIRECTORY: i32 = 0o40000;
#[allow(dead_code)]
#[cfg(not(target_arch = "aarch64"))]
pub const O_NOFOLLOW: i32 = 0o400000; // Don't follow symlinks
#[cfg(target_arch = "aarch64")]
#[allow(dead_code)]
pub const O_NOFOLLOW: i32 = 0o100000;
#[allow(dead_code)]
pub const O_NOATIME: i32 = 0o1000000; // Don't update access time
pub const O_CLOEXEC: i32 = 0o2000000; // Close-on-exec
#[allow(dead_code)]
pub const O_SYNC: i32 = O_DSYNC; // Data and metadata sync
#[allow(dead_code)]
pub const O_PATH: i32 = 0o10000000; // Path-based operations only
#[allow(dead_code)]
pub const O_TMPFILE: i32 = 0o20000000 | O_DIRECTORY; // Create unnamed temporary file

// VFS flags are architecture-independent. On AArch64 Linux the directory,
// no-follow, direct and large-file bits differ from the native VFS values.
/// The status flags `F_GETFL` reports for a file opened with `flags`: all but
/// those that only act during the open. 64-bit kernels add `O_LARGEFILE`, and
/// an `O_PATH` open keeps only the flags that select a name.
fn open_status_flags(flags: i32) -> u32 {
    if flags & O_PATH != 0 {
        return (flags & (O_PATH | O_DIRECTORY | O_NOFOLLOW)) as u32;
    }
    let transient = O_CREAT | O_EXCL | O_NOCTTY | O_TRUNC | O_CLOEXEC;
    let flags = flags & !transient;
    #[cfg(target_pointer_width = "64")]
    let flags = flags | O_LARGEFILE;
    flags as u32
}

fn native_open_flags(flags: i32) -> u32 {
    let mut native = (flags & !(O_DIRECTORY | O_NOFOLLOW | O_DIRECT | O_LARGEFILE)) as u32;
    if flags & O_DIRECTORY != 0 {
        native |= scarlet_abi::fs::VFS_O_DIRECTORY;
    }
    if flags & O_NOFOLLOW != 0 {
        native |= scarlet_abi::fs::VFS_O_NOFOLLOW;
    }
    if flags & O_DIRECT != 0 {
        native |= 0x4000;
    }
    native
}

// Linux input readers request evdev read/write access. A published input
// capability carries only the receive side; the resulting Evdev object still
// denies writes, so this retry cannot inject events.
fn open_from_evdev_compatible(
    vfs: &crate::fs::vfs_v2::manager::VfsManager,
    base_entry: &alloc::sync::Arc<crate::fs::vfs_v2::core::VfsEntry>,
    base_mount: &alloc::sync::Arc<crate::fs::vfs_v2::mount_tree::MountPoint>,
    path: &str,
    flags: u32,
) -> Result<crate::object::KernelObject, crate::fs::FileSystemError> {
    match vfs.open_from(base_entry, base_mount, path, flags) {
        Err(original)
            if original.kind == crate::fs::FileSystemErrorKind::PermissionDenied
                && flags & scarlet_abi::fs::VFS_O_ACCMODE == scarlet_abi::fs::VFS_O_RDWR =>
        {
            let object = vfs.open_from(
                base_entry,
                base_mount,
                path,
                flags & !scarlet_abi::fs::VFS_O_ACCMODE,
            )?;
            if crate::abi::linux::device::evdev::is_receive_only_input(&object) {
                Ok(object)
            } else {
                Err(original)
            }
        }
        result => result,
    }
}

use crate::device::DeviceCapability;

impl LinuxStat {
    /// Create a new LinuxStat from Scarlet FileMetadata
    pub fn from_metadata(metadata: &crate::fs::FileMetadata) -> Self {
        let st_mode = match metadata.file_type {
            FileType::RegularFile => S_IFREG,
            FileType::Directory => S_IFDIR,
            FileType::CharDevice(_) => S_IFCHR,
            FileType::BlockDevice(_) => S_IFBLK,
            FileType::SymbolicLink(_) => S_IFLNK,
            FileType::Pipe => S_IFIFO,
            FileType::Socket(_) => S_IFSOCK,
            FileType::Unknown => S_IFREG, // Default to regular file
        };
        let permissions = if let Some(access) = metadata.permissions.inode() {
            access.mode
        } else {
            (if metadata.permissions.readable() {
                S_IRUSR | S_IRGRP | S_IXGRP | S_IROTH
            } else {
                0
            } | if metadata.permissions.writable() {
                S_IWUSR
            } else {
                0
            } | if metadata.permissions.executable() {
                S_IXUSR | S_IXGRP | S_IXOTH
            } else {
                0
            })
        };
        let st_mode = st_mode | permissions;

        Self {
            st_dev: 0, // Virtual device ID
            st_ino: metadata.file_id,
            st_mode,
            st_nlink: metadata.link_count as u32,
            st_uid: metadata
                .permissions
                .inode()
                .map_or(0, |access| access.owner.principal.0),
            st_gid: metadata
                .permissions
                .inode()
                .map_or(0, |access| access.owner.group.0),
            // Preserve Scarlet's device identity across pathname and fd stat.
            // Reporting zero for every device makes Wine mistake a terminal
            // for /dev/null and disable all debug channels.
            st_rdev: match &metadata.file_type {
                FileType::CharDevice(info) | FileType::BlockDevice(info) => info.device_id as u64,
                _ => 0,
            },
            __pad1: 0,
            st_size: metadata.size as i64,
            st_blksize: 4096, // Standard block size
            __pad2: 0,
            // 512-byte units of the 4096-byte blocks files are allocated in.
            st_blocks: (metadata.size.div_ceil(4096) * 8) as i64,
            st_atime: metadata.accessed_time as i64,
            st_atime_nsec: 0,
            st_mtime: metadata.modified_time as i64,
            st_mtime_nsec: 0,
            st_ctime: metadata.created_time as i64,
            st_ctime_nsec: 0,
            __unused4: 0,
            __unused5: 0,
        }
    }
}

pub(super) fn proc_exe_linux_stat(inode: u64, target_size: usize) -> LinuxStat {
    LinuxStat {
        st_dev: 0,
        st_ino: inode,
        st_mode: S_IFLNK | 0o777,
        st_nlink: 1,
        st_uid: 0,
        st_gid: 0,
        st_rdev: 0,
        __pad1: 0,
        st_size: target_size as i64,
        st_blksize: 4096,
        __pad2: 0,
        st_blocks: 0,
        st_atime: 0,
        st_atime_nsec: 0,
        st_mtime: 0,
        st_mtime_nsec: 0,
        st_ctime: 0,
        st_ctime_nsec: 0,
        __unused4: 0,
        __unused5: 0,
    }
}

// Zero denotes an unknown device; 1, 2 and 3 identify anonymous pipes,
// sockets and inodes.
// Keep the complete native filesystem identity and fail rather than alias it.
fn filesystem_device(identity: u64) -> Result<u64, usize> {
    identity.checked_add(3).ok_or(errno::EOVERFLOW)
}

fn apply_node_attributes(
    stat: &mut LinuxStat,
    metadata: &crate::fs::FileMetadata,
    node: &dyn crate::fs::vfs_v2::core::VfsNode,
) -> Result<(), usize> {
    if let Some(filesystem) = node
        .filesystem()
        .and_then(|filesystem| filesystem.upgrade())
    {
        stat.st_dev = filesystem_device(filesystem.fs_id().get())?;
    }
    if metadata.permissions.inode().is_none()
        && let Some(owner) = node.owner_identity()
    {
        stat.st_uid = owner.principal.0;
        stat.st_gid = owner.group.0;
    }
    Ok(())
}

/// eventfd, epoll, timerfd and their like share one inode on Linux: it has
/// no file type, and the mode `0600`.
fn anonymous_inode_stat() -> LinuxStat {
    let mut stat = proc_exe_linux_stat(1, 0);
    stat.st_dev = 3;
    stat.st_mode = 0o600;
    stat
}

/// Descriptor metadata must also describe anonymous pipes, which expose
/// StreamOps but intentionally do not implement FileObject.
fn stat_from_object(
    object: &crate::object::KernelObject,
    handle: u32,
) -> Result<(LinuxStat, u64), usize> {
    use crate::fs::vfs_v2::core::VfsFileObject;

    if let crate::object::KernelObject::MountNamespace(namespace) = object {
        return Ok((super::mount_namespace::object_stat(namespace), 0));
    }
    #[cfg(feature = "network")]
    if let crate::object::KernelObject::Socket(socket) = object {
        let (identity, owner) = crate::network::NetworkManager::get_manager()
            .socket_handle_identity(socket.as_arc())
            .ok_or(errno::EBADF)?;
        let mut stat = proc_exe_linux_stat(identity, 0);
        stat.st_dev = 2;
        stat.st_mode = S_IFSOCK | 0o777;
        stat.st_uid = owner.principal.0;
        stat.st_gid = owner.group.0;
        return Ok((stat, 0));
    }
    let pipe = object.as_pipe();
    let mode = if pipe.is_some() {
        S_IFIFO | 0o600
    } else {
        let Some(file) = object.as_file() else {
            return Ok((anonymous_inode_stat(), 0));
        };
        if let Some(vfs_file) = file.as_any().downcast_ref::<VfsFileObject>() {
            let node = vfs_file.get_vfs_entry().node();
            let metadata = node
                .metadata()
                .map_err(|error| errno::from_fs_error(&error))?;
            let mut stat = LinuxStat::from_metadata(&metadata);
            apply_node_attributes(&mut stat, &metadata, node.as_ref())?;
            return Ok((stat, metadata.created_time));
        }
        if file.as_any().is::<super::memfd::MemfdFile>() {
            let metadata = file.metadata().map_err(stream_error_to_errno)?;
            return Ok((LinuxStat::from_metadata(&metadata), metadata.created_time));
        }
        // Synthetic proc files and DevFS objects need not be VfsFileObject.
        // Preserve their type and identity when opened again or duplicated.
        if let Ok(metadata) = file.metadata() {
            if matches!(
                metadata.file_type,
                FileType::RegularFile
                    | FileType::Directory
                    | FileType::CharDevice(_)
                    | FileType::BlockDevice(_)
            ) {
                return Ok((LinuxStat::from_metadata(&metadata), metadata.created_time));
            }
        }
        S_IFCHR | 0o666
    };

    Ok((
        LinuxStat {
            // Keep anonymous pipe identities separate from VFS inode numbers.
            st_dev: if pipe.is_some() { 1 } else { 0 },
            st_ino: pipe
                .and_then(|pipe| pipe.pipe_id())
                .unwrap_or(handle as u64),
            st_mode: mode,
            st_nlink: 1,
            st_uid: 0,
            st_gid: 0,
            st_rdev: if mode & S_IFMT == S_IFCHR {
                handle as u64
            } else {
                0
            },
            __pad1: 0,
            st_size: 0,
            st_blksize: 4096,
            __pad2: 0,
            st_blocks: 0,
            st_atime: 0,
            st_atime_nsec: 0,
            st_mtime: 0,
            st_mtime_nsec: 0,
            st_ctime: 0,
            st_ctime_nsec: 0,
            __unused4: 0,
            __unused5: 0,
        },
        0,
    ))
}

fn stat_from_fd(
    abi: &LinuxAbi,
    task: &crate::task::Task,
    fd: usize,
) -> Result<(LinuxStat, u64), usize> {
    let handle = abi.get_handle(fd).ok_or(errno::EBADF)?;
    if is_epoll_handle(handle) {
        return Ok((anonymous_inode_stat(), 0));
    }
    let object = task.handle_table.get(handle).ok_or(errno::EBADF)?;
    stat_from_object(&object, handle)
}

fn write_linux_stat(
    task: &crate::task::Task,
    userspace_address: usize,
    statistics: &LinuxStat,
) -> Result<(), usize> {
    if userspace_address == 0 {
        return Err(errno::EFAULT);
    }
    // SAFETY: `LinuxStat` is a fully initialized `repr(C)` plain-data value;
    // the resulting bytes are copied out before `statistics` can be dropped.
    let bytes = unsafe {
        core::slice::from_raw_parts(
            statistics as *const LinuxStat as *const u8,
            core::mem::size_of::<LinuxStat>(),
        )
    };
    if copy_to_user_pagewise(userspace_address, bytes, &task) == bytes.len() {
        Ok(())
    } else {
        Err(errno::EFAULT)
    }
}

fn write_linux_statx(
    task: &crate::task::Task,
    userspace_address: usize,
    statistics: &LinuxStatx,
) -> Result<(), usize> {
    if userspace_address == 0 {
        return Err(errno::EFAULT);
    }
    let bytes = unsafe {
        core::slice::from_raw_parts(
            statistics as *const LinuxStatx as *const u8,
            core::mem::size_of::<LinuxStatx>(),
        )
    };
    if copy_to_user_pagewise(userspace_address, bytes, &task) == bytes.len() {
        Ok(())
    } else {
        Err(errno::EFAULT)
    }
}

fn statx_timestamp_from_secs(seconds: u64) -> LinuxStatxTimestamp {
    LinuxStatxTimestamp {
        tv_sec: seconds as i64,
        tv_nsec: 0,
        __reserved: 0,
    }
}

fn fill_statx_from_stat(
    statx: &mut LinuxStatx,
    stat: &LinuxStat,
    created_time: u64,
    requested_mask: u32,
) {
    let supported_mask = STATX_BASIC_STATS | STATX_BTIME;
    let effective_mask = if requested_mask == 0 {
        STATX_BASIC_STATS
    } else {
        requested_mask
    };

    statx.stx_mask = supported_mask & effective_mask;
    statx.stx_blksize = stat.st_blksize as u32;
    statx.stx_attributes = 0;
    statx.stx_nlink = stat.st_nlink;
    statx.stx_uid = stat.st_uid;
    statx.stx_gid = stat.st_gid;
    statx.stx_mode = stat.st_mode as u16;
    statx.__spare0 = [0; 1];
    statx.stx_ino = stat.st_ino;
    statx.stx_size = stat.st_size as u64;
    statx.stx_blocks = stat.st_blocks as u64;
    statx.stx_attributes_mask = 0;
    statx.stx_atime = statx_timestamp_from_secs(stat.st_atime as u64);
    statx.stx_btime = statx_timestamp_from_secs(created_time);
    statx.stx_ctime = statx_timestamp_from_secs(stat.st_ctime as u64);
    statx.stx_mtime = statx_timestamp_from_secs(stat.st_mtime as u64);
    // Linux/glibc's 64-bit dev_t encoding, also used by stat/fstat above.
    statx.stx_rdev_major =
        (((stat.st_rdev >> 8) & 0xfff) | ((stat.st_rdev >> 32) & 0xfffff000)) as u32;
    statx.stx_rdev_minor = ((stat.st_rdev & 0xff) | ((stat.st_rdev >> 12) & 0xffffff00)) as u32;
    statx.stx_dev_major =
        (((stat.st_dev >> 8) & 0xfff) | ((stat.st_dev >> 32) & 0xfffff000)) as u32;
    statx.stx_dev_minor = ((stat.st_dev & 0xff) | ((stat.st_dev >> 12) & 0xffffff00)) as u32;
    statx.stx_mnt_id = 0;
    statx.stx_dio_mem_align = 0;
    statx.stx_dio_offset_align = 0;
    statx.stx_subvol = 0;
    statx.stx_atomic_write_unit_min = 0;
    statx.stx_atomic_write_unit_max = 0;
    statx.stx_atomic_write_segments_max = 0;
    statx.stx_dio_read_offset_align = 0;
    statx.__spare3 = [0; 9];
}

// /// Convert Scarlet DirectoryEntry to Linux Dirent and write to buffer
// fn read_directory_as_Linux_dirent(buf_ptr: *mut u8, count: usize, buffer_data: &[u8]) -> usize {
//     if count < Dirent::DIRENT_SIZE {
//         return 0; // Buffer too small for even one entry
//     }

//     // Parse DirectoryEntry from buffer data
//     if let Some(dir_entry) = DirectoryEntry::parse(buffer_data) {
//         // Convert Scarlet DirectoryEntry to Linux Dirent
//         let inum = (dir_entry.file_id & 0xFFFF) as u16; // Use lower 16 bits as inode number
//         let name = dir_entry.name_str().unwrap_or("");

//         let Linux_dirent = Dirent::new(inum, name);

//         // Check if we have enough space
//         if count >= Dirent::DIRENT_SIZE {
//             // Copy the dirent to the buffer
//             let dirent_bytes = Linux_dirent.as_bytes();
//             unsafe {
//                 core::ptr::copy_nonoverlapping(
//                     dirent_bytes.as_ptr(),
//                     buf_ptr,
//                     Dirent::DIRENT_SIZE
//                 );
//             }
//             return Dirent::DIRENT_SIZE;
//         }
//     }

//     0 // No data or error
// }

const MAX_PATH_LENGTH: usize = 1024; // Increased to handle long command lines
const MAX_ARG_COUNT: usize = 64;

/// Linux sys_exec system call implementation
/// Executes a program specified by the given path, replacing the current process image with a new one.
/// Also allows passing arguments and environment variables to the new program.
///
/// Arguments:
/// - abi: LinuxAbi context
/// - trapframe: Trapframe containing syscall arguments
///
/// Returns:
/// - 0 on success
/// - usize::MAX (Linux -1) on error
#[allow(dead_code)]
pub fn sys_exec(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();

    // Increment PC to avoid infinite loop if execve fails
    trapframe.increment_pc_next(&task);

    // Get arguments from trapframe
    let path_ptr = trapframe.get_arg(0);
    let argv_ptr = trapframe.get_arg(1);

    // Parse path
    let path_str = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        Ok(path) if path.is_empty() => return errno::to_result(errno::ENOENT),
        Ok(path) => match to_absolute_path_v2(&task, &path) {
            Ok(abs_path) => abs_path,
            Err(_) => return errno::to_result(errno::EIO),
        },
        Err(crate::library::std::string::StringConversionError::ExceedsMaxLength) => {
            return errno::to_result(errno::ENAMETOOLONG);
        }
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    let path_str = if let Some(selector) = proc_exe_selector(&path_str) {
        match resolve_proc_exe_identity(&task, &path_str, selector) {
            Ok(identity) => identity.path,
            Err(error) => return errno::to_result(error),
        }
    } else {
        path_str
    };

    // Parse argv and envp
    let argv_strings =
        match parse_string_array_from_userspace(&task, argv_ptr, MAX_ARG_COUNT, MAX_PATH_LENGTH) {
            Ok(args) => args,
            Err(
                crate::library::std::string::StringConversionError::ExceedsMaxLength
                | crate::library::std::string::StringConversionError::TooManyStrings,
            ) => {
                return errno::to_result(errno::E2BIG);
            }
            Err(_) => return errno::to_result(errno::EFAULT),
        };

    // Convert Vec<String> to Vec<&str> for TransparentExecutor
    let argv_refs: Vec<&str> = argv_strings.iter().map(|s| s.as_str()).collect();

    // Use TransparentExecutor for cross-ABI execution
    match TransparentExecutor::execute_binary(&path_str, &argv_refs, &[], &task, trapframe) {
        Ok(_) => {
            crate::task::wake_task_waiters(task.get_id());
            // execve normally should not return on success - the process is replaced
            // However, if ABI module sets trapframe return value and returns here,
            // we should respect that value instead of hardcoding 0
            trapframe.get_return_value()
        }
        Err(_) => {
            // Execution failed - return error code
            // The trap handler will automatically set trapframe return value from our return
            usize::MAX // Error return value
        }
    }
}

#[repr(i32)]
#[allow(dead_code)]
enum OpenMode {
    ReadOnly = 0x000,
    WriteOnly = 0x001,
    ReadWrite = 0x002,
    Create = 0x200,
    Truncate = 0x400,
}

/// Native unmount is a detach operation: existing files and mappings retain
/// their mount. Only Linux MNT_DETACH has these semantics. Normal busy-checked
/// unmount and force/expiry modes require separate native support.
pub fn sys_umount2(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let address = trapframe.get_arg(0);
    let flags = trapframe.get_arg(1);
    trapframe.increment_pc_next(&task);
    if !task
        .credentials
        .read()
        .permits(crate::shield::identity::MANAGE_MOUNTS)
    {
        return errno::to_result(errno::EPERM);
    }
    if flags != 2 {
        return errno::to_result(errno::EOPNOTSUPP);
    }
    let path = match parse_c_string_from_userspace(&task, address, MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    if path.is_empty() {
        return errno::to_result(errno::ENOENT);
    }
    let Some(fs) = task.get_vfs() else {
        return errno::to_result(errno::EIO);
    };
    let _composition = crate::executor::syscall::lock_composition();
    if crate::executor::syscall::is_root_path(&fs, &path) {
        return errno::to_result(errno::EBUSY);
    }
    fs.unmount(&path).map_or_else(
        |error| errno::to_result(errno::from_fs_error(&error)),
        |_| 0,
    )
}

/// Translate Linux mount requests to immutable native mount restrictions.
/// Propagation requests use native peer groups and downstream channels.
pub fn sys_mount(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let target = trapframe.get_arg(1);
    let flags = trapframe.get_arg(3);
    let fstype = trapframe.get_arg(2);
    let data = trapframe.get_arg(4);
    trapframe.increment_pc_next(&task);
    let path = match parse_c_string_from_userspace(&task, target, MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    if flags & (0x40000 | 0x80000 | 0x100000) != 0 {
        return change_mount_propagation(&task, &path, flags).map_or_else(errno::to_result, |_| 0);
    }
    if !task
        .credentials
        .read()
        .permits(crate::shield::identity::MANAGE_MOUNTS)
    {
        return errno::to_result(errno::EPERM);
    }
    if flags & 0x1000 != 0 {
        if flags & !(0x1000 | 0x4000) != 0 {
            return errno::to_result(errno::EOPNOTSUPP);
        }
        let source =
            match parse_c_string_from_userspace(&task, trapframe.get_arg(0), MAX_PATH_LENGTH) {
                Ok(path) => path,
                Err(_) => return errno::to_result(errno::EFAULT),
            };
        let fs = match task.get_vfs() {
            Some(fs) => fs,
            None => return errno::to_result(errno::EIO),
        };
        let _composition = crate::executor::syscall::lock_composition();
        return fs
            .bind_mount_recursive(&source, &path, flags & 0x4000 != 0)
            .map_or_else(|e| errno::to_result(errno::from_fs_error(&e)), |_| 0);
    }
    // Propagation/remount requests do not carry a filesystem type. Reject
    // unsupported operations before interpreting their intentionally null pointers.
    if flags & !0xe != 0 {
        return errno::to_result(errno::EOPNOTSUPP);
    }
    let fstype = match parse_c_string_from_userspace(&task, fstype, MAX_PATH_LENGTH) {
        Ok(value) => value,
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    let options = if data == 0 {
        String::new()
    } else {
        match parse_c_string_from_userspace(&task, data, MAX_PATH_LENGTH) {
            Ok(value) => value,
            Err(_) => return errno::to_result(errno::EFAULT),
        }
    };
    if fstype == "cgroup2" {
        return super::cgroup::mount(&task, &path, flags, &options)
            .map_or_else(errno::to_result, |_| 0);
    }
    if fstype == "cpuset" && options.is_empty() {
        return super::cgroup::mount(&task, &path, flags, "cpuset")
            .map_or_else(errno::to_result, |_| 0);
    }
    if fstype == "cgroup" && options == "cpuset" {
        return super::cgroup::mount(&task, &path, flags, &options)
            .map_or_else(errno::to_result, |_| 0);
    }
    mount_tmpfs(&task, &path, &fstype, flags, &options).map_or_else(errno::to_result, |_| 0)
}

pub(crate) fn mount_tmpfs(
    task: &crate::task::Task,
    path: &str,
    fstype: &str,
    flags: usize,
    options: &str,
) -> Result<(), usize> {
    use crate::fs::vfs_v2::mount_tree::MountRestrictions;
    if !task
        .credentials
        .read()
        .permits(crate::shield::identity::MANAGE_MOUNTS)
    {
        return Err(errno::EPERM);
    }
    if path.is_empty() {
        return Err(errno::ENOENT);
    }
    // MS_NOSUID, MS_NODEV, MS_NOEXEC. Read-only, bind, remount and other
    // filesystems require their actual native operations before acceptance.
    if flags & !0xe != 0 || fstype != "tmpfs" {
        return Err(errno::EOPNOTSUPP);
    }
    let mut restrictions = 0;
    if flags & 2 != 0 {
        restrictions |= MountRestrictions::NO_PRIVILEGE_GAIN;
    }
    if flags & 4 != 0 {
        restrictions |= MountRestrictions::NO_DEVICES;
    }
    if flags & 8 != 0 {
        restrictions |= MountRestrictions::NO_EXECUTE;
    }
    let mut mode = 0o1777;
    let mut driver_options = String::new();
    for option in options.split(',').filter(|part| !part.is_empty()) {
        if let Some(value) = option.strip_prefix("mode=") {
            mode = u32::from_str_radix(value, 8).map_err(|_| errno::EINVAL)?;
            if mode & !0o7777 != 0 {
                return Err(errno::EINVAL);
            }
        } else if let Some(value) = option
            .strip_prefix("uid=")
            .or_else(|| option.strip_prefix("gid="))
        {
            let id = value.parse::<u32>().map_err(|_| errno::EINVAL)?;
            // Mount owners are applied to the fresh root by the tmpfs driver;
            // the numeric identity is Shield authority, never a Linux-only bit.
            let _ = id;
            if !driver_options.is_empty() {
                driver_options.push(',');
            }
            driver_options.push_str(option);
        } else if option.starts_with("size=") {
            if !driver_options.is_empty() {
                driver_options.push(',');
            }
            driver_options.push_str(option);
        } else {
            return Err(errno::EOPNOTSUPP);
        }
    }
    let fs = task.get_vfs().ok_or(errno::EIO)?;
    let _composition = crate::executor::syscall::lock_composition();
    if crate::executor::syscall::is_root_path(&fs, path) {
        return Err(errno::EBUSY);
    }
    if !driver_options.is_empty() {
        driver_options.push(',');
    }
    driver_options.push_str(&alloc::format!("mode={mode:o}"));
    let filesystem = crate::fs::get_fs_driver_manager()
        .create_from_option_string("tmpfs", &driver_options)
        .map_err(|e| match e.kind {
            crate::fs::FileSystemErrorKind::InvalidOperation => errno::EINVAL,
            crate::fs::FileSystemErrorKind::NotSupported => errno::EOPNOTSUPP,
            _ => errno::from_fs_error(&e),
        })?;

    fs.mount(filesystem, path, restrictions)
        .map_err(|e| errno::from_fs_error(&e))
}

pub(crate) fn change_mount_propagation(
    task: &crate::task::Task,
    path: &str,
    flags: usize,
) -> Result<(), usize> {
    if !task
        .credentials
        .read()
        .permits(crate::shield::identity::MANAGE_MOUNTS)
    {
        return Err(errno::EPERM);
    }
    if path.is_empty() {
        return Err(errno::ENOENT);
    }
    use crate::fs::vfs_v2::propagation::Propagation;
    const MS_REC: usize = 0x4000;
    let mode = match flags & !MS_REC {
        0x40000 => Propagation::Private,
        0x80000 => Propagation::Downstream,
        0x100000 => Propagation::Shared,
        _ => return Err(errno::EOPNOTSUPP),
    };
    let fs = task.get_vfs().ok_or(errno::EIO)?;
    let _composition = crate::executor::syscall::lock_composition();
    fs.set_mount_propagation(path, mode, flags & MS_REC != 0)
        .map_err(|e| {
            if e.kind == crate::fs::FileSystemErrorKind::InvalidPath {
                errno::EINVAL
            } else {
                errno::from_fs_error(&e)
            }
        })
}

/// Open one of the synthesized process, pressure or quota names of `/proc`.
#[cfg(procfs)]
fn open_synthesized_directory(
    abi: &mut LinuxAbi,
    task: &crate::task::Task,
    absolute: &str,
    flags: i32,
) -> Option<usize> {
    if let Some(fd) = super::proc_fd::open_process_directory(abi, task, absolute, flags) {
        return Some(fd);
    }
    if let Some(fd) = super::proc_fd::open_task_directory(abi, task, absolute, flags) {
        return Some(fd);
    }
    if let Some(fd) = super::pressure::open(abi, task, absolute, flags) {
        return Some(fd);
    }
    if let Some(fd) = super::quota::open_proc_quota_file(abi, task, absolute, flags) {
        return Some(fd);
    }
    if super::proc_fd::is_self_fd_directory(absolute) {
        return Some(super::proc_fd::open_self_fd_directory(abi, task, flags));
    }
    None
}

/// Linux sys_openat implementation for Scarlet VFS v2
///
/// Opens a file relative to a directory file descriptor (dirfd) and path.
/// If dirfd == AT_FDCWD, uses the current working directory as the base.
/// Otherwise, resolves the base directory from the file descriptor.
/// Uses VfsManager::open_relative for safe and efficient path resolution.
///
/// Arguments:
/// - abi: LinuxAbi context
/// - trapframe: Trapframe containing syscall arguments
///
/// Returns:
/// - File descriptor on success
/// - usize::MAX (Linux -1) on error
pub fn sys_openat(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let dirfd = trapframe.get_arg(0) as i32;
    let path_ptr = trapframe.get_arg(1);
    let flags = trapframe.get_arg(2) as i32;

    // Increment PC to avoid infinite loop if openat fails
    trapframe.increment_pc_next(&task);

    // Parse path from user space
    let path_str = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(crate::library::std::string::StringConversionError::ExceedsMaxLength) => {
            return errno::to_result(errno::ENAMETOOLONG);
        }
        Err(_) => return errno::to_result(errno::EFAULT), // Invalid UTF-8 or bad address
    };

    let path_str = remap_shm_path(&path_str);

    // Returning the named directory for O_TMPFILE makes callers believe they
    // received a regular temporary file. APT then writes its signed metadata
    // to that directory and rejects the repository. Until unnamed VFS files
    // exist, report unsupported so callers can use their mkstemp fallback.
    if flags & 0o20000000 != 0 {
        if flags & O_TMPFILE != O_TMPFILE || flags & 3 == 0 {
            return errno::to_result(errno::EINVAL);
        }
        return errno::to_result(errno::EOPNOTSUPP);
    }

    // crate::println!("sys_openat: epc={:#x}, dirfd={}, path='{}', flags={:#o}", trapframe.epc, dirfd, path_str, flags);

    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return errno::to_result(errno::EIO),
    };

    let (dirfd, path_str) = if proc_directory_path(abi, &task, dirfd).is_some() {
        match path_at_to_absolute(abi, &task, &vfs, dirfd, &path_str) {
            Ok(path) => (-100, path),
            Err(error) => return errno::to_result(error),
        }
    } else {
        (dirfd, path_str)
    };

    let absolute = path_at_to_absolute(abi, &task, &vfs, dirfd, &path_str).ok();
    if let Some(absolute) = absolute.clone() {
        if let Some(fd) = abi.extensions.open(abi, &task, &absolute, flags) {
            return fd;
        }
        // The synthesized `/proc` and `/sys` files describe a system of
        // processes; an image without the `procfs` component has no such
        // names, and these paths resolve in its file system like any other.
        #[cfg(procfs)]
        if let Some(fd) = open_synthesized_directory(abi, &task, &absolute, flags) {
            return fd;
        }
        // `/dev/stdout`, `/proc/self/fd/1` and links to them (images link
        // their logs to `/dev/stdout`) open what the descriptor has. Those
        // names are not files, so a link to one fails to open as a file:
        // follow links only then, after the open below, except where the
        // open would create the link's target.
        if let Some(fd) = named_descriptor(&absolute) {
            return reopen_descriptor(abi, &task, fd, flags);
        }
        if flags & O_CREAT != 0
            && let Some(fd) = own_descriptor(&vfs, &absolute)
        {
            return reopen_descriptor(abi, &task, fd, flags);
        }
        #[cfg(procfs)]
        if let Some(fd) = super::mount_namespace::open(abi, &task, &absolute, flags) {
            return fd;
        }
        #[cfg(procfs)]
        if let Some(fd) = super::proc_text::open_proc_text_file(abi, &task, &absolute, flags) {
            return fd;
        }
    }

    // Determine base directory (entry and mount) for path resolution
    use crate::fs::vfs_v2::core::VfsFileObject;

    const AT_FDCWD: i32 = -100;
    let (base_entry, base_mount) = if dirfd == AT_FDCWD || path_str.starts_with('/') {
        // Use current working directory as base
        vfs.get_cwd().unwrap_or_else(|| {
            let root_mount = vfs.mount_tree.root_mount.read().clone();
            (root_mount.root.clone(), root_mount)
        })
    } else {
        // Use directory file descriptor as base
        let handle = match abi.get_handle(dirfd as usize) {
            Some(h) => h,
            None => return errno::to_result(errno::EBADF), // Bad file descriptor
        };
        let kernel_obj = match task.handle_table.get(handle) {
            Some(obj) => obj,
            None => return errno::to_result(errno::EBADF), // Bad file descriptor
        };
        let file_obj = match kernel_obj.as_file() {
            Some(f) => f,
            None => return errno::to_result(errno::ENOTDIR), // Not a directory
        };
        let Some(vfs_file_obj) = file_obj.as_any().downcast_ref::<VfsFileObject>() else {
            return errno::to_result(errno::ENOTDIR);
        };
        (
            vfs_file_obj.get_vfs_entry().clone(),
            vfs_file_obj.get_mount_point().clone(),
        )
    };

    // Open the file using VfsManager::open_relative
    // Apply a few Linux-compat path translations for devices
    let mapped_path = if path_str == "/dev/tty" {
        match crate::abi::linux::device::tty::controlling_tty_path(&task, &vfs) {
            Some(path) => path,
            None => return errno::to_result(errno::ENXIO),
        }
    } else if let Some(rest) = path_str.strip_prefix("/dev/vc/") {
        // Map /dev/vc/N -> /dev/ttyN; if ttyN doesn't exist, we may further alias below
        alloc::format!("/dev/tty{}", rest)
    } else if let Some(n) = path_str.strip_prefix("/dev/tty") {
        // If requesting a numbered tty other than 0, alias to tty0 for minimal support
        // This is a compatibility shim until multiple VTs are implemented
        if n != "0" && n.chars().all(|c| c.is_ascii_digit()) {
            "/dev/tty0".to_string()
        } else {
            path_str.clone()
        }
    } else {
        path_str.clone()
    };

    // crate::println!("sys_openat: attempting to open '{}' with flags {:#o} (dirfd={})", mapped_path, flags, dirfd);

    // // Log flags details
    // let flags_table = [
    //     (O_RDONLY, "O_RDONLY"),
    //     (O_WRONLY, "O_WRONLY"),
    //     (O_RDWR, "O_RDWR"),
    //     (O_CREAT, "O_CREAT"),
    //     (O_EXCL, "O_EXCL"),
    //     (O_TRUNC, "O_TRUNC"),
    //     (O_APPEND, "O_APPEND"),
    //     (O_DIRECTORY, "O_DIRECTORY"),
    //     (O_CLOEXEC, "O_CLOEXEC"),
    // ];
    // for (flag, name) in flags_table.iter() {
    //     if (flags & *flag) != 0 {
    //         crate::println!("  Flag set: {}", name);
    //     }
    // }

    let native_flags = native_open_flags(flags);
    let result = if flags & O_CREAT != 0 {
        let mode = trapframe.get_arg(3) as u32 & !abi.umask & 0o7777;
        vfs.open_at_with_driver_flags(
            Some((&base_entry, &base_mount)),
            &mapped_path,
            native_flags,
            mode,
        )
    } else {
        open_from_evdev_compatible(&vfs, &base_entry, &base_mount, &mapped_path, native_flags)
    };
    let kernel_obj = match result {
        Ok(object) => object,
        Err(error) => {
            if flags & O_CREAT == 0
                && error.kind == crate::fs::FileSystemErrorKind::NotFound
                && let Some(fd) = absolute
                    .as_deref()
                    .and_then(|absolute| own_descriptor(&vfs, absolute))
            {
                return reopen_descriptor(abi, &task, fd, flags);
            }
            return errno::to_result(errno::from_fs_error(&error));
        }
    };

    if path_str == "/dev/tty"
        && !crate::abi::linux::device::tty::is_controlling_tty_object(&task, &kernel_obj)
    {
        return errno::to_result(errno::ENXIO);
    }

    let kernel_obj = match super::log::wrap_device(kernel_obj, flags) {
        Ok(object) => object,
        Err(error) => return errno::to_result(error),
    };
    let kernel_obj = crate::abi::linux::device::evdev::wrap(kernel_obj);

    // Post-open flag handling (O_DIRECTORY, O_TRUNC, O_APPEND)
    if let Some(file_obj) = kernel_obj.as_file() {
        if (flags & O_DIRECTORY) != 0 {
            if let Ok(meta) = file_obj.metadata() {
                if !matches!(meta.file_type, FileType::Directory) {
                    return errno::to_result(errno::ENOTDIR);
                }
            }
        }
        if flags & O_TRUNC != 0
            && flags & O_CREAT == 0
            && file_obj
                .metadata()
                .is_ok_and(|m| m.file_type == FileType::RegularFile)
        {
            if let Err(error) = file_obj.truncate(0) {
                return errno::to_result(stream_error_to_errno(error));
            }
        }
        if (flags & O_APPEND) != 0 {
            let _ = file_obj.seek(SeekFrom::End(0));
        }
    }
    if crate::abi::linux::device::tty::check_open_allowed(&kernel_obj).is_err() {
        return errno::to_result(errno::EBUSY);
    }
    if (flags & O_NOCTTY) == 0 {
        crate::abi::linux::device::tty::try_auto_acquire_controlling_tty(&kernel_obj);
    }

    // Preserve the open-file access mode for dup and SCM_RIGHTS transfers.
    let mut handle_metadata = crate::object::handle::HandleMetadata::default();
    handle_metadata.access_mode = match flags & 0x3 {
        0 => crate::object::handle::AccessMode::ReadOnly,
        1 => crate::object::handle::AccessMode::WriteOnly,
        2 => crate::object::handle::AccessMode::ReadWrite,
        _ => return errno::to_result(errno::EINVAL),
    };
    let handle = task
        .handle_table
        .insert_with_metadata(kernel_obj, handle_metadata);
    match handle {
        Ok(handle) => {
            match abi.allocate_fd(handle as u32) {
                Ok(fd) => {
                    // crate::println!("sys_openat: allocated fd {} for '{}'", fd, path_str);
                    // Initialize file status flags (e.g., O_NONBLOCK) from open flags
                    let status_flags = open_status_flags(flags);
                    let _ = abi.set_file_status_flags(fd, status_flags);
                    if flags & O_CLOEXEC != 0 {
                        let _ = abi.set_fd_flags(fd, FD_CLOEXEC);
                    }

                    // Propagate non-blocking to the underlying object Selectable if available
                    if let Some(obj) = task.handle_table.get(handle) {
                        if let Some(sel) = obj.as_selectable() {
                            sel.set_nonblocking(((status_flags as i32) & O_NONBLOCK) != 0);
                        }
                        if let Some(file) = obj.as_file() {
                            log_mozc_ipc_file(file, "openat", fd);
                        }
                    }
                    fd
                }
                Err(_) => errno::to_result(errno::EMFILE), // Too many open files
            }
        }
        Err(_) => errno::to_result(errno::ENFILE), // Handle table full
    }
}

/// The descriptor a path names when it is one of the process's own:
/// `/dev/stdin`, `/dev/stdout`, `/dev/stderr`, `/dev/fd/N` and
/// `/proc/self/fd/N`, or a symbolic link that leads to one.
/// The descriptor a path names itself (`/dev/stdout`, `/proc/self/fd/1`).
fn named_descriptor(path: &str) -> Option<usize> {
    match path {
        "/dev/stdin" => return Some(0),
        "/dev/stdout" => return Some(1),
        "/dev/stderr" => return Some(2),
        _ => {}
    }
    ["/dev/fd/", "/proc/self/fd/", "/proc/thread-self/fd/"]
        .iter()
        .find_map(|prefix| path.strip_prefix(prefix))
        .and_then(|number| number.parse().ok())
}

/// The descriptor a path names, itself or through symbolic links.
fn own_descriptor(vfs: &crate::fs::VfsManager, absolute: &str) -> Option<usize> {
    let named = named_descriptor;
    let mut path = String::from(absolute);
    let options = crate::fs::vfs_v2::manager::PathResolutionOptions { no_follow: true };
    // As many links as path resolution follows.
    for _ in 0..40 {
        if let Some(fd) = named(&path) {
            return Some(fd);
        }
        let (entry, _) = vfs.resolve_path_with_options(&path, &options).ok()?;
        let FileType::SymbolicLink(target) = entry.node().file_type().ok()? else {
            return None;
        };
        path = if target.starts_with('/') {
            target
        } else {
            let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
            alloc::format!("{directory}/{target}")
        };
    }
    None
}

/// Open descriptor `fd` again, as Linux opens `/proc/self/fd/N`: a new
/// descriptor for the same open file.
fn reopen_descriptor(abi: &mut LinuxAbi, task: &crate::task::Task, fd: usize, flags: i32) -> usize {
    let Some(old_handle) = abi.get_handle(fd) else {
        return errno::to_result(errno::ENOENT);
    };
    let Some((object, metadata)) = task.handle_table.clone_for_dup(old_handle) else {
        return errno::to_result(errno::ENOENT);
    };
    let Ok(handle) = task.handle_table.insert_with_metadata(object, metadata) else {
        return errno::to_result(errno::ENFILE);
    };
    match abi.allocate_fd(handle as u32) {
        Ok(new_fd) => {
            if let Some(status) = abi.get_file_status_flags(fd) {
                let _ = abi.set_file_status_flags(new_fd, status);
            }
            let cloexec = if flags & O_CLOEXEC != 0 {
                FD_CLOEXEC
            } else {
                0
            };
            let _ = abi.set_fd_flags(new_fd, cloexec);
            new_fd
        }
        Err(_) => {
            let _ = task.handle_table.remove(handle);
            errno::to_result(errno::EMFILE)
        }
    }
}

pub fn sys_dup(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let fd = trapframe.get_arg(0) as usize;
    trapframe.increment_pc_next(&task);

    // Get handle from Linux fd
    if let Some(old_handle) = abi.get_handle(fd) {
        if is_epoll_handle(old_handle) {
            return duplicate_epoll_fd(abi, fd, 0, false);
        }
        // Use clone_for_dup to get proper dup() semantics (increments Pipe reader/writer counts etc.)
        if let Some((kernel_obj, metadata)) = task.handle_table.clone_for_dup(old_handle) {
            let handle = task.handle_table.insert_with_metadata(kernel_obj, metadata);
            match handle {
                Ok(new_handle) => {
                    match abi.allocate_fd(new_handle as u32) {
                        Ok(new_fd) => {
                            if let Some(flags) = abi.get_file_status_flags(fd) {
                                let _ = abi.set_file_status_flags(new_fd, flags);
                            }
                            // dup never inherits FD_CLOEXEC, including the
                            // native handle metadata used by exec.
                            let _ = abi.set_fd_flags(new_fd, 0);
                            new_fd
                        }
                        Err(_) => errno::to_result(errno::EMFILE), // Too many open files
                    }
                }
                Err(_) => errno::to_result(errno::ENFILE), // Handle table full
            }
        } else {
            errno::to_result(errno::EBADF) // Handle not found in handle table
        }
    } else {
        errno::to_result(errno::EBADF) // Invalid file descriptor
    }
}

pub fn sys_dup3(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let oldfd = trapframe.get_arg(0) as usize;
    let newfd = trapframe.get_arg(1) as usize;
    let flags = trapframe.get_arg(2) as u32;
    trapframe.increment_pc_next(&task);

    // dup3 does not allow oldfd and newfd to be the same
    if oldfd == newfd {
        return errno::to_result(errno::EINVAL);
    }

    // Only O_CLOEXEC flag is valid for dup3
    if flags != 0 && flags != (O_CLOEXEC as u32) {
        return errno::to_result(errno::EINVAL);
    }
    if newfd >= super::MAX_FDS {
        return errno::to_result(errno::EBADF);
    }

    // Get handle from old fd
    if let Some(old_handle) = abi.get_handle(oldfd) {
        if is_epoll_handle(old_handle) {
            if newfd >= super::MAX_FDS {
                return errno::to_result(errno::EBADF);
            }
            let status = abi.get_file_status_flags(oldfd).unwrap_or(0);
            if let Some(replaced) = abi.remove_fd(newfd) {
                if !is_epoll_handle(replaced) {
                    if let Some(object) = task.handle_table.remove(replaced) {
                        abi.close_descriptor_object(&task, &object);
                    }
                }
            }
            if abi.allocate_specific_fd(newfd, old_handle).is_err() {
                return errno::to_result(errno::EBUSY);
            }
            let _ = abi.set_file_status_flags(newfd, status);
            let _ = abi.set_fd_flags(newfd, if flags != 0 { FD_CLOEXEC } else { 0 });
            return newfd;
        }
        // Use clone_for_dup to get proper dup() semantics (increments Pipe reader/writer counts etc.)
        if let Some((kernel_obj, metadata)) = task.handle_table.clone_for_dup(old_handle) {
            let handle = task.handle_table.insert_with_metadata(kernel_obj, metadata);
            match handle {
                Ok(new_handle) => {
                    // Close newfd if it's already open
                    if abi.get_handle(newfd).is_some() {
                        if let Some(old_new_handle) = abi.remove_fd(newfd) {
                            if let Some(object) = task.handle_table.remove(old_new_handle) {
                                abi.close_descriptor_object(&task, &object);
                            }
                        }
                    }

                    // Allocate specific fd
                    match abi.allocate_specific_fd(newfd, new_handle as u32) {
                        Ok(()) => {
                            if let Some(status_flags) = abi.get_file_status_flags(oldfd) {
                                let _ = abi.set_file_status_flags(newfd, status_flags);
                            }
                            // Clear inherited CloseOnExec metadata as well:
                            // shells restore stdio from CLOEXEC saved fds.
                            let _ =
                                abi.set_fd_flags(newfd, if flags != 0 { FD_CLOEXEC } else { 0 });
                            newfd
                        }
                        Err(_) => errno::to_result(errno::EBUSY),
                    }
                }
                Err(_) => errno::to_result(errno::ENFILE), // Handle table full
            }
        } else {
            errno::to_result(errno::EBADF)
        }
    } else {
        errno::to_result(errno::EBADF)
    }
}

pub fn sys_close(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let fd = trapframe.get_arg(0) as usize;
    trapframe.increment_pc_next(&task);

    // Get handle from Linux fd and remove mapping
    if let Some(handle) = abi.remove_fd(fd) {
        if is_epoll_handle(handle) {
            // Forked tasks may still hold this epoll instance. The registry is
            // shared by handle, so closing one descriptor cannot discard it.
            return 0;
        }
        if let Some(object) = task.handle_table.remove(handle) {
            // POSIX locks are released by closing any fd for this inode,
            // even when another duplicate or separately opened fd stays live.
            abi.close_descriptor_object(&task, &object);
            0
        } else {
            errno::to_result(errno::EBADF)
        }
    } else {
        errno::to_result(errno::EBADF)
    }
}

// One read must remain one stream operation across user pages. In particular,
// a terminal's WouldBlock is not EOF, and consuming one page must not wait for
// another line merely because the destination crosses a page boundary.
fn read_stream_to_user(
    read: impl FnOnce(&mut [u8]) -> Result<usize, StreamError>,
    task: &crate::task::Task,
    address: usize,
    count: usize,
) -> Result<usize, usize> {
    use crate::object::capability::memory_mapping::AccessOp;
    // As with readv, bound staging allocation; a short stream read is legal.
    let length = count.min(1024 * 1024);
    if length == 0 {
        return Ok(0);
    }
    if address == 0 {
        return Err(errno::EFAULT);
    }
    address.checked_add(length - 1).ok_or(errno::EFAULT)?;
    #[cfg(feature = "unikernel")]
    let direct_buffers = task.uses_direct_kernel_buffers();
    #[cfg(not(feature = "unikernel"))]
    let direct_buffers = false;
    if !direct_buffers {
        let mut offset = 0;
        while offset < length {
            let cursor = address + offset;
            task.vm_manager
                .translate_to_phys_with_access(cursor, AccessOp::Store)
                .ok_or(errno::EFAULT)?;
            offset += (crate::environment::PAGE_SIZE
                - (cursor & (crate::environment::PAGE_SIZE - 1)))
                .min(length - offset);
        }
    }
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(length)
        .map_err(|_| errno::ENOMEM)?;
    buffer.resize(length, 0);
    let amount = match read(&mut buffer) {
        Ok(amount) => amount.min(length),
        Err(StreamError::EndOfStream) => return Ok(0),
        Err(error) => return Err(stream_error_to_errno(error)),
    };
    let copied = if direct_buffers {
        crate::library::std::usercopy::copy_to_user(task, address, &buffer[..amount])
            .map(|_| amount)
            .unwrap_or(0)
    } else {
        crate::library::std::usercopy::copy_to_user_prefix(
            &task.vm_manager,
            address,
            &buffer[..amount],
        )
    };
    if amount != 0 && copied == 0 {
        Err(errno::EFAULT)
    } else {
        Ok(copied)
    }
}

/// Validate access on the handle, including descriptors inherited from the
/// native ABI. Their Linux status flags may not describe the access mode.
fn io_handle(
    abi: &LinuxAbi,
    task: &crate::task::Task,
    fd: usize,
    writing: bool,
) -> Result<u32, usize> {
    use crate::object::handle::AccessMode;
    let handle = abi.get_data_handle(fd).ok_or(errno::EBADF)?;
    if is_epoll_handle(handle) {
        // The registry holds epoll instances; they have no contents.
        return Err(errno::EINVAL);
    }
    let metadata = task.handle_table.get_metadata(handle).ok_or(errno::EBADF)?;
    if matches!(
        (metadata.access_mode, writing),
        (AccessMode::ReadOnly, true) | (AccessMode::WriteOnly, false)
    ) {
        return Err(errno::EBADF);
    }
    Ok(handle)
}

/// As [`io_handle`], for `pread` and `pwrite`: whether the object has offsets
/// at all is checked before the descriptor's access mode.
fn positional_handle(
    abi: &LinuxAbi,
    task: &crate::task::Task,
    fd: usize,
    writing: bool,
) -> Result<u32, usize> {
    let handle = abi.get_data_handle(fd).ok_or(errno::EBADF)?;
    if is_epoll_handle(handle) {
        return Err(errno::ESPIPE);
    }
    let object = task.handle_table.get(handle).ok_or(errno::EBADF)?;
    let Some(file) = object.as_file() else {
        return Err(errno::ESPIPE);
    };
    let handle = io_handle(abi, task, fd, writing)?;
    if !writing
        && file
            .metadata()
            .is_ok_and(|metadata| metadata.file_type == FileType::Directory)
    {
        return Err(errno::EISDIR);
    }
    Ok(handle)
}

// TTY status lives on the open file object, shared by dup/fork and native
// handles. A descriptor's cached flags can become stale when an alias changes
// O_NONBLOCK, including clearing it again.
fn vfs_file(
    object: &crate::object::KernelObject,
) -> Option<&crate::fs::vfs_v2::core::VfsFileObject> {
    object.as_file()?.as_any().downcast_ref()
}

/// `pwrite` on an `O_APPEND` file: append, but leave the file position alone.
fn append_in_place(
    file: &dyn crate::object::capability::FileObject,
    buffer: &[u8],
) -> Result<usize, StreamError> {
    let position = file.seek(SeekFrom::Current(0))?;
    let written = file.append(buffer);
    file.seek(SeekFrom::Start(position))?;
    written
}

fn appends(object: &crate::object::KernelObject) -> bool {
    vfs_file(object).is_some_and(|file| file.status_flags() & scarlet_abi::fs::VFS_O_APPEND != 0)
}

fn current_file_status_flags(abi: &LinuxAbi, task: &crate::task::Task, fd: usize) -> Option<u32> {
    let mut flags = abi.get_file_status_flags(fd)?;
    let handle = abi.get_handle(fd)?;
    if is_epoll_handle(handle) {
        return Some(flags | O_RDWR as u32);
    }
    if let Some(object) = task.handle_table.get(handle) {
        if let Some(file) = vfs_file(&object) {
            // Duplicates share the open file's append mode.
            flags &= !(O_APPEND as u32);
            if file.status_flags() & scarlet_abi::fs::VFS_O_APPEND != 0 {
                flags |= O_APPEND as u32;
            }
        }
        if object.as_socket().is_some() || object.as_counter().is_some() {
            flags |= O_RDWR as u32;
        }
        if crate::abi::linux::device::tty::is_tty_ioctl_target(
            crate::abi::linux::device::tty::TIOCGWINSZ,
            &object,
        ) || super::log::is_log_file(&object)
        {
            if let Some(selectable) = object.as_selectable() {
                flags &= !(O_NONBLOCK as u32);
                if selectable.is_nonblocking() {
                    flags |= O_NONBLOCK as u32;
                }
            }
        }
    }
    Some(flags)
}

// Objects may return WouldBlock even for a blocking descriptor. Retry after
// readiness instead of inventing EOF or EPERM.
fn read_stream_retry(
    stream: &dyn crate::object::capability::StreamOps,
    buffer: &mut [u8],
    nonblocking: bool,
    mut wait: impl FnMut() -> Result<(), StreamError>,
) -> Result<usize, StreamError> {
    loop {
        match stream.read(buffer) {
            Err(StreamError::WouldBlock) if !nonblocking => wait()?,
            result => return result,
        }
    }
}

pub fn sys_read(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    use crate::object::capability::selectable::{ReadyInterest, SelectWaitOutcome};
    let task = mytask().unwrap();
    let fd = trapframe.get_arg(0);
    let user_buf = trapframe.get_arg(1);
    let count = trapframe.get_arg(2);
    trapframe.increment_pc_next(&task);

    let handle = match io_handle(abi, &task, fd, false) {
        Ok(handle) => handle,
        Err(error) => return errno::to_result(error),
    };
    let Some(object) = task.handle_table.get(handle) else {
        return errno::to_result(errno::EBADF);
    };
    if let Some(result) = super::log::read_to_user(&object, &task, trapframe, user_buf, count) {
        return result;
    }
    if object
        .as_file()
        .and_then(|file| file.metadata().ok())
        .is_some_and(|metadata| matches!(metadata.file_type, FileType::Directory))
    {
        return errno::to_result(errno::EISDIR);
    }
    let Some(stream) = object.as_stream() else {
        return errno::to_result(errno::EINVAL);
    };
    // An eventfd transfers its 8-byte value or nothing.
    if object.as_counter().is_some() && count < 8 {
        return errno::to_result(errno::EINVAL);
    }
    if count == 0 {
        return 0;
    }
    let selectable = object.as_selectable();
    // The open description may also be shared through an inherited/duplicated
    // handle or SCM_RIGHTS. Its nonblocking state can outlive the local fd flags.
    let nonblocking = current_file_status_flags(abi, &task, fd)
        .is_some_and(|flags| flags as i32 & O_NONBLOCK != 0)
        || selectable.is_some_and(|selectable| selectable.is_nonblocking());
    let read = |buffer: &mut [u8]| {
        read_stream_retry(stream, buffer, nonblocking, || {
            let Some(selectable) = selectable else {
                return Err(StreamError::WouldBlock);
            };
            if linux_poll_interrupted(abi, &task) {
                return Err(StreamError::Interrupted);
            }
            if selectable.wait_until_ready(ReadyInterest::read(), trapframe, None, 0)
                == SelectWaitOutcome::Interrupted
                || linux_poll_interrupted(abi, &task)
            {
                return Err(StreamError::Interrupted);
            }
            Ok(())
        })
    };
    read_stream_to_user(read, &task, user_buf, count).unwrap_or_else(errno::to_result)
}

/// Wait until the stream may make progress, then restart the call: the trap
/// path re-executes the syscall because the PC was not advanced.
fn wait_and_restart(trapframe: &mut Trapframe) -> usize {
    crate::sync::park::block_current(trapframe);
    usize::MAX
}

pub fn sys_write(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let fd = trapframe.get_arg(0) as usize;
    let user_buf = trapframe.get_arg(1);
    let count = trapframe.get_arg(2) as usize;

    trapframe.increment_pc_next(&task);

    let handle = match io_handle(abi, &task, fd, true) {
        Ok(h) => h,
        Err(error) => return errno::to_result(error),
    };

    let kernel_obj = match task.handle_table.get(handle) {
        Some(obj) => obj,
        None => return errno::to_result(errno::EBADF),
    };
    if let Some(result) = super::log::write_from_user(&kernel_obj, &task, user_buf, count) {
        return result;
    }

    #[cfg(feature = "network")]
    if let Some(local) = kernel_obj
        .as_socket()
        .and_then(crate::network::local::LocalSocket::from_socket_object)
        .filter(|socket| socket.is_datagram())
    {
        if count > crate::network::local::MAX_DATAGRAM_BYTES {
            return errno::to_result(errno::EMSGSIZE);
        }
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(count).is_err() {
            return errno::to_result(errno::ENOMEM);
        }
        bytes.resize(count, 0);
        if crate::library::std::usercopy::copy_from_user(&task, user_buf, &mut bytes).is_err() {
            return errno::to_result(errno::EFAULT);
        }
        let nonblocking = current_file_status_flags(abi, &task, fd)
            .is_some_and(|flags| flags as i32 & O_NONBLOCK != 0);
        return local
            .send_datagram(
                bytes,
                Vec::new(),
                &crate::network::SocketAddress::Unspecified,
                nonblocking,
            )
            .map_or_else(
                |error| {
                    errno::to_result(
                        crate::network::socket::socket_io_error_to_native_errno(&error) as usize,
                    )
                },
                |n| n,
            );
    }
    let stream = match kernel_obj.as_stream() {
        Some(stream) => stream,
        None => return errno::to_result(errno::EINVAL),
    };
    if kernel_obj.as_counter().is_some() && count < 8 {
        return errno::to_result(errno::EINVAL);
    }

    if count == 0 {
        return stream
            .write_empty()
            .unwrap_or_else(|error| errno::to_result(stream_error_to_errno(error)));
    }
    let nonblocking = current_file_status_flags(abi, &task, fd)
        .map(|f| ((f as i32) & O_NONBLOCK) != 0)
        .unwrap_or(false)
        || kernel_obj
            .as_selectable()
            .is_some_and(|selectable| selectable.is_nonblocking());

    // Keep one write as one stream operation. Splitting a <= PIPE_BUF write
    // defeats the pipe's atomic capacity check. Bionic also writes an entire
    // GNU RELRO segment at once and requires the complete result.
    let length = count.min((i32::MAX as usize) & !(crate::environment::PAGE_SIZE - 1));
    if user_buf == 0 || user_buf.checked_add(length - 1).is_none() {
        return errno::to_result(errno::EFAULT);
    }
    let mut buffer = Vec::new();
    if buffer.try_reserve_exact(length).is_err() {
        return errno::to_result(errno::ENOMEM);
    }
    buffer.resize(length, 0);
    if crate::library::std::usercopy::copy_from_user(&task, user_buf, &mut buffer).is_err() {
        return errno::to_result(errno::EFAULT);
    }

    // Preserve the legacy retry behavior for a write wholly inside one page.
    let page_offset = user_buf & (crate::environment::PAGE_SIZE - 1);
    match stream.write(&buffer) {
        Ok(n) => {
            if let Some(file) = kernel_obj.as_file() {
                log_mozc_ipc_file(file, "write", n);
            }
            n
        }
        Err(StreamError::WouldBlock)
            if !nonblocking && count <= crate::environment::PAGE_SIZE - page_offset =>
        {
            wait_and_restart(trapframe)
        }
        Err(error) => errno::to_result(stream_error_to_errno(error)),
    }
}

/// sendfile(out_fd, in_fd, offset, count): copy from a file to any writable
/// descriptor, through a kernel buffer. With `offset`, the file is read there
/// and its own position stays; without, from and past its position.
pub fn sys_sendfile(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    use crate::library::std::usercopy::{copy_from_user, copy_to_user};
    use crate::object::capability::selectable::{ReadyInterest, SelectWaitOutcome};
    let task = mytask().unwrap();
    let out_fd = trapframe.get_arg(0);
    let in_fd = trapframe.get_arg(1);
    let offset_address = trapframe.get_arg(2);
    let count = trapframe.get_arg(3);
    trapframe.increment_pc_next(&task);

    let input = match io_handle(abi, &task, in_fd, false) {
        Ok(handle) => task.handle_table.get(handle),
        Err(error) => return errno::to_result(error),
    };
    let Some(input) = input else {
        return errno::to_result(errno::EBADF);
    };
    let Some(file) = input.as_file() else {
        return errno::to_result(errno::EINVAL);
    };
    let output = match io_handle(abi, &task, out_fd, true) {
        Ok(handle) => task.handle_table.get(handle),
        Err(error) => return errno::to_result(error),
    };
    let Some(output) = output else {
        return errno::to_result(errno::EBADF);
    };
    let Some(stream) = output.as_stream() else {
        return errno::to_result(errno::EINVAL);
    };

    let position = if offset_address != 0 {
        let mut bytes = [0u8; 8];
        if copy_from_user(&task, offset_address, &mut bytes).is_err() {
            return errno::to_result(errno::EFAULT);
        }
        let position = i64::from_ne_bytes(bytes);
        if position < 0 {
            return errno::to_result(errno::EINVAL);
        }
        position as u64
    } else {
        match file.seek(SeekFrom::Current(0)) {
            Ok(position) => position,
            Err(error) => return errno::to_result(stream_error_to_errno(error)),
        }
    };
    let nonblocking = current_file_status_flags(abi, &task, out_fd)
        .is_some_and(|flags| flags as i32 & O_NONBLOCK != 0)
        || output
            .as_selectable()
            .is_some_and(|selectable| selectable.is_nonblocking());

    // One bounded chunk per call; a short count is legal and callers loop.
    let length = count.min(256 * 1024);
    if length == 0 {
        return 0;
    }
    let mut buffer = Vec::new();
    if buffer.try_reserve_exact(length).is_err() {
        return errno::to_result(errno::ENOMEM);
    }
    buffer.resize(length, 0);
    let read = match file.read_at(position, &mut buffer) {
        Ok(read) => read.min(length),
        Err(StreamError::EndOfStream) => 0,
        Err(error) => return errno::to_result(stream_error_to_errno(error)),
    };
    if read == 0 {
        return 0;
    }
    let written = loop {
        match stream.write(&buffer[..read]) {
            Ok(written) => break written.min(read),
            Err(StreamError::WouldBlock) if !nonblocking => {
                let Some(selectable) = output.as_selectable() else {
                    return errno::to_result(errno::EAGAIN);
                };
                if linux_poll_interrupted(abi, &task)
                    || selectable.wait_until_ready(ReadyInterest::write(), trapframe, None, 0)
                        == SelectWaitOutcome::Interrupted
                    || linux_poll_interrupted(abi, &task)
                {
                    return errno::to_result(errno::EINTR);
                }
            }
            Err(error) => return errno::to_result(stream_error_to_errno(error)),
        }
    };
    let next = position + written as u64;
    if offset_address != 0 {
        if copy_to_user(&task, offset_address, &(next as i64).to_ne_bytes()).is_err() {
            return errno::to_result(errno::EFAULT);
        }
    } else if let Err(error) = file.seek(SeekFrom::Start(next)) {
        return errno::to_result(stream_error_to_errno(error));
    }
    written
}

pub fn sys_preadv(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    positional_vector_io(abi, trapframe, false)
}

pub fn sys_pwritev(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    positional_vector_io(abi, trapframe, true)
}

fn positional_vector_io(abi: &mut LinuxAbi, trapframe: &mut Trapframe, write: bool) -> usize {
    use crate::library::std::usercopy::{copy_from_user, copy_to_user};
    let task = mytask().unwrap();
    let fd = trapframe.get_arg(0);
    let iov_addr = trapframe.get_arg(1);
    let iov_count = trapframe.get_arg(2);
    // Linux's pos_l/pos_h are machine words, not two fixed u32 halves.
    #[cfg(target_pointer_width = "64")]
    let position = trapframe.get_arg(3) as i64;
    #[cfg(target_pointer_width = "32")]
    let position = ((trapframe.get_arg(3) as u64) | ((trapframe.get_arg(4) as u64) << 32)) as i64;
    let flags = abi.get_file_status_flags(fd).unwrap_or(0);
    let result = (|| -> usize {
        if position < 0 || iov_count > 1024 {
            return errno::to_result(errno::EINVAL);
        }
        let handle = match positional_handle(abi, &task, fd, write) {
            Ok(handle) => handle,
            Err(error) => return errno::to_result(error),
        };
        let Some(object) = task.handle_table.get(handle) else {
            return errno::to_result(errno::EBADF);
        };
        let Some(file) = object.as_file() else {
            return errno::to_result(if object.as_stream().is_some() {
                errno::ESPIPE
            } else {
                errno::EBADF
            });
        };
        let mut raw = vec![0; iov_count * core::mem::size_of::<IoVec>()];
        if copy_from_user(&task, iov_addr, &mut raw).is_err() {
            return errno::to_result(errno::EFAULT);
        }
        let mut iovecs = Vec::with_capacity(iov_count);
        let mut total = 0usize;
        for bytes in raw.chunks_exact(core::mem::size_of::<IoVec>()) {
            // IoVec contains only a pointer and usize; all bit patterns are valid.
            let iov = unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast::<IoVec>()) };
            total = match total.checked_add(iov.iov_len) {
                Some(n) if n <= isize::MAX as usize => n,
                _ => return errno::to_result(errno::EINVAL),
            };
            iovecs.push(iov);
        }
        // Bound staging memory and issue one file operation, preserving the
        // shared file position and gather/scatter ordering. A short I/O is legal.
        let transfer = total.min(1024 * 1024);
        if transfer == 0 {
            return 0;
        }
        if position.checked_add(transfer as i64).is_none() {
            return errno::to_result(errno::EINVAL);
        }
        let mut buffer = Vec::new();
        if buffer.try_reserve_exact(transfer).is_err() {
            return errno::to_result(errno::ENOMEM);
        }
        buffer.resize(transfer, 0);
        if write {
            let mut copied = 0;
            for iov in &iovecs {
                let count = iov.iov_len.min(transfer - copied);
                if copy_from_user(
                    &task,
                    iov.iov_base as usize,
                    &mut buffer[copied..copied + count],
                )
                .is_err()
                {
                    return errno::to_result(errno::EFAULT);
                }
                copied += count;
                if copied == transfer {
                    break;
                }
            }
            let written = if appends(&object) {
                append_in_place(file, &buffer)
            } else {
                file.write_at(position as u64, &buffer)
            };
            match written {
                Ok(n) => n,
                Err(error) => errno::to_result(stream_error_to_errno(error)),
            }
        } else {
            let read = match file.read_at(position as u64, &mut buffer) {
                Ok(n) => n,
                Err(error) => return errno::to_result(stream_error_to_errno(error)),
            };
            let mut copied = 0;
            for iov in &iovecs {
                let count = iov.iov_len.min(read - copied);
                if copy_to_user(
                    &task,
                    iov.iov_base as usize,
                    &buffer[copied..copied + count],
                )
                .is_err()
                {
                    return if copied != 0 {
                        copied
                    } else {
                        errno::to_result(errno::EFAULT)
                    };
                }
                copied += count;
                if copied == read {
                    break;
                }
            }
            copied
        }
    })();
    if result == errno::to_result(errno::EAGAIN) && flags & O_NONBLOCK as u32 == 0 {
        wait_and_restart(trapframe)
    } else {
        trapframe.increment_pc_next(&task);
        result
    }
}

pub fn sys_pread64(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    use crate::{environment::PAGE_SIZE, library::std::usercopy::copy_to_user};

    let task = mytask().unwrap();
    let fd = trapframe.get_arg(0) as usize;
    let buf_addr = trapframe.get_arg(1);
    let count = trapframe.get_arg(2) as usize;
    let position = trapframe.get_arg(3) as i64;

    if position < 0 {
        trapframe.increment_pc_next(&task);
        return errno::to_result(errno::EINVAL);
    }

    let handle = match positional_handle(abi, &task, fd, false) {
        Ok(handle) => handle,
        Err(error) => {
            trapframe.increment_pc_next(&task);
            return errno::to_result(error);
        }
    };

    if count == 0 {
        trapframe.increment_pc_next(&task);
        return 0;
    }

    let kernel_obj = match task.handle_table.get(handle) {
        Some(obj) => obj,
        None => {
            trapframe.increment_pc_next(&task);
            return errno::to_result(errno::EBADF);
        }
    };

    let file = match kernel_obj.as_file() {
        Some(file) => file,
        None => {
            trapframe.increment_pc_next(&task);
            if kernel_obj.as_stream().is_some() {
                return errno::to_result(errno::ESPIPE);
            }
            return errno::to_result(errno::EBADF);
        }
    };

    let nonblocking = abi
        .get_file_status_flags(fd)
        .map(|f| ((f as i32) & O_NONBLOCK) != 0)
        .unwrap_or(false);

    if buf_addr == 0 || buf_addr.checked_add(count - 1).is_none() {
        trapframe.increment_pc_next(&task);
        return errno::to_result(errno::EFAULT);
    }
    let capacity = count.min(PAGE_SIZE);
    let mut buffer = Vec::new();
    if buffer.try_reserve_exact(capacity).is_err() {
        trapframe.increment_pc_next(&task);
        return errno::to_result(errno::ENOMEM);
    }
    buffer.resize(capacity, 0);

    let single_page = count <= PAGE_SIZE - (buf_addr & (PAGE_SIZE - 1));
    let mut total_read = 0;
    let mut error = None;
    while total_read < count {
        let address = buf_addr + total_read;
        let page_offset = address & (PAGE_SIZE - 1);
        let chunk = (PAGE_SIZE - page_offset).min(count - total_read);
        if task
            .vm_manager
            .translate_to_kva_for_write(address)
            .is_none()
        {
            error = Some(errno::EFAULT);
            break;
        }
        let offset = position as u64 + total_read as u64;
        let read = match file.read_at(offset, &mut buffer[..chunk]) {
            Ok(read) => read.min(chunk),
            Err(StreamError::EndOfStream) => break,
            Err(StreamError::WouldBlock) if !nonblocking => {
                if single_page {
                    return wait_and_restart(trapframe);
                }
                break;
            }
            Err(err) => {
                error = Some(stream_error_to_errno(err));
                break;
            }
        };
        if copy_to_user(&task, address, &buffer[..read]).is_err() {
            error = Some(errno::EFAULT);
            break;
        }
        total_read += read;
        if read < chunk {
            break;
        }
    }
    trapframe.increment_pc_next(&task);
    if total_read == 0
        && let Some(error) = error
    {
        return errno::to_result(error);
    }
    total_read
}

pub fn sys_pwrite64(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let fd = trapframe.get_arg(0) as usize;
    let buf_addr = trapframe.get_arg(1);
    let count = trapframe.get_arg(2) as usize;
    let position = trapframe.get_arg(3) as i64;

    if position < 0 {
        trapframe.increment_pc_next(&task);
        return errno::to_result(errno::EINVAL);
    }

    let handle = match positional_handle(abi, &task, fd, true) {
        Ok(handle) => handle,
        Err(error) => {
            trapframe.increment_pc_next(&task);
            return errno::to_result(error);
        }
    };

    if count == 0 {
        trapframe.increment_pc_next(&task);
        return 0;
    }

    // A user range can span unrelated physical pages. A short pwrite is legal,
    // so bound the kernel staging allocation while preserving its file offset.
    const MAX_TRANSFER: usize = 1024 * 1024;
    let transfer = count.min(MAX_TRANSFER);
    let mut buffer = Vec::new();
    if buffer.try_reserve_exact(transfer).is_err() {
        trapframe.increment_pc_next(&task);
        return errno::to_result(errno::ENOMEM);
    }
    buffer.resize(transfer, 0);
    if copy_from_user_pagewise(&mut buffer, buf_addr, &task) != transfer {
        trapframe.increment_pc_next(&task);
        return errno::to_result(errno::EFAULT);
    }

    let kernel_obj = match task.handle_table.get(handle) {
        Some(obj) => obj,
        None => {
            trapframe.increment_pc_next(&task);
            return errno::to_result(errno::EBADF);
        }
    };

    let file = match kernel_obj.as_file() {
        Some(file) => file,
        None => {
            trapframe.increment_pc_next(&task);
            if kernel_obj.as_stream().is_some() {
                return errno::to_result(errno::ESPIPE);
            }
            return errno::to_result(errno::EBADF);
        }
    };

    let nonblocking = abi
        .get_file_status_flags(fd)
        .map(|f| ((f as i32) & O_NONBLOCK) != 0)
        .unwrap_or(false);

    // Linux appends whatever the offset: `O_APPEND` wins over `pwrite`.
    let written = if appends(&kernel_obj) {
        append_in_place(file, &buffer)
    } else {
        file.write_at(position as u64, &buffer)
    };
    match written {
        Ok(n) => {
            trapframe.increment_pc_next(&task);
            n
        }
        Err(StreamError::WouldBlock) => {
            if nonblocking {
                trapframe.increment_pc_next(&task);
                errno::to_result(errno::EAGAIN)
            } else {
                wait_and_restart(trapframe)
            }
        }
        Err(err) => {
            trapframe.increment_pc_next(&task);
            errno::to_result(stream_error_to_errno(err))
        }
    }
}

fn stream_error_to_errno(err: StreamError) -> usize {
    match err {
        StreamError::EndOfStream => errno::SUCCESS,
        StreamError::WouldBlock | StreamError::TimedOut => errno::EAGAIN,
        StreamError::IoError => errno::EIO,
        StreamError::Closed => errno::EBADF,
        StreamError::InvalidArgument => errno::EINVAL,
        StreamError::Interrupted => errno::EINTR,
        StreamError::Cancelled => errno::ECANCELED,
        StreamError::PermissionDenied => errno::EACCES,
        StreamError::DeviceError => errno::EIO,
        StreamError::NotSupported | StreamError::SeekError => errno::ESPIPE,
        StreamError::NoSpace => errno::ENOSPC,
        StreamError::BrokenPipe => errno::EPIPE,
        StreamError::FileSystemError(fs_err) => errno::from_fs_error(&fs_err),
        StreamError::Other(_) => errno::EIO,
    }
}

/// Linux writev system call implementation
///
/// This system call writes data from multiple buffers (I/O vectors) to a file descriptor.
/// It provides scatter-gather I/O functionality, allowing efficient writes from multiple
/// non-contiguous memory regions in a single system call.
///
/// # Arguments
/// - fd: File descriptor
/// - iovec: Array of iovec structures describing the buffers
/// - iovcnt: Number of iovec structures in the array
///
/// # Returns
/// - Number of bytes written on success
/// - usize::MAX on error
pub fn sys_writev(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    sys_vectored_io(abi, trapframe, false)
}

pub fn sys_lseek(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let fd = trapframe.get_arg(0) as usize;
    let offset = trapframe.get_arg(1) as i64;
    let whence = trapframe.get_arg(2) as i32;

    // Increment PC to avoid infinite loop if lseek fails
    trapframe.increment_pc_next(&task);

    let Some(handle) = abi.get_data_handle(fd) else {
        return errno::to_result(errno::EBADF);
    };
    if !(0..=4).contains(&whence) {
        return errno::to_result(errno::EINVAL);
    }
    // Linux accepts and ignores a seek on these.
    if is_epoll_handle(handle) {
        return 0;
    }
    let Some(kernel_obj) = task.handle_table.get(handle) else {
        return errno::to_result(errno::EBADF);
    };
    if kernel_obj.as_counter().is_some() {
        return 0;
    }
    let Some(file) = kernel_obj.as_file() else {
        return errno::to_result(errno::ESPIPE);
    };
    let metadata = file.metadata().ok();
    let size = metadata
        .as_ref()
        .filter(|metadata| metadata.file_type == FileType::RegularFile)
        .map(|metadata| metadata.size as i64);
    const SEEK_DATA: i32 = 3;
    const SEEK_HOLE: i32 = 4;
    let (offset, whence) = match (whence, size) {
        // Without block maps a file is all data, with a hole at its end;
        // Linux file systems that cannot tell answer the same.
        (SEEK_DATA | SEEK_HOLE, Some(size)) => {
            if offset < 0 || offset >= size {
                return errno::to_result(errno::ENXIO);
            }
            (if whence == SEEK_DATA { offset } else { size }, 0)
        }
        (SEEK_DATA | SEEK_HOLE, None) => return errno::to_result(errno::EINVAL),
        (2, Some(size)) if size.checked_add(offset).is_none_or(|end| end < 0) => {
            return errno::to_result(errno::EINVAL);
        }
        // A directory has no end to seek from.
        (2, None) if metadata.is_some_and(|metadata| metadata.file_type == FileType::Directory) => {
            return errno::to_result(errno::EINVAL);
        }
        _ => (offset, whence),
    };
    // POSIX seeking (past the end too) where the file implements it, as the
    // native ABI seeks; otherwise the file's own cursor movement.
    let result = match file.seek_signed(offset, whence as u32) {
        Err(StreamError::NotSupported) => match whence {
            0 if offset >= 0 => file.seek(SeekFrom::Start(offset as u64)),
            0 => return errno::to_result(errno::EINVAL),
            1 => file.seek(SeekFrom::Current(offset)),
            _ => file.seek(SeekFrom::End(offset)),
        },
        result => result,
    };
    match result {
        Ok(pos) => pos as usize,
        Err(error) => errno::to_result(stream_error_to_errno(error)),
    }
}

// // Create device file
// pub fn sys_mknod(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
//     let task = mytask().unwrap();
//     trapframe.increment_pc_next(task);
//     let name_ptr = task.vm_manager.translate_vaddr(trapframe.get_arg(0)).unwrap() as *const u8;
//     let name = get_path_str_v2(name_ptr).unwrap();
//     let path = to_absolute_path_v2(&task, &name).unwrap();

//     let major = trapframe.get_arg(1) as u32;
//     let minor = trapframe.get_arg(2) as u32;

//     match (major, minor) {
//         (1, 0) => {
//             // Create a console device
//             let console_dev = Some(DeviceManager::get_manager().register_device(Arc::new(
//                 crate::abi::Linux::drivers::console::ConsoleDevice::new(0, "console")
//             )));

//             let vfs = task.vfs.read().clone().unwrap();
//             let _res = vfs.create_file(&path, FileType::CharDevice(
//                 DeviceFileInfo {
//                     device_id: console_dev.unwrap(),
//                     device_type: crate::device::DeviceType::Char,
//                 }
//             ));
//             // crate::println!("Created console device at {}", path);
//         },
//         _ => {},
//     }
//     0
// }

// pub fn sys_fstat(abi: &mut LinuxAbi, trapframe: &mut crate::arch::Trapframe) -> usize {
//     let fd = trapframe.get_arg(0) as usize;

//     let task = mytask()
//         .expect("sys_fstat: No current task found");
//     trapframe.increment_pc_next(task); // Increment the program counter

//     let stat_ptr = task.vm_manager.translate_vaddr(trapframe.get_arg(1) as usize)
//         .expect("sys_fstat: Failed to translate stat pointer") as *mut Stat;

//     // Get handle from Linux fd
//     let handle = match abi.get_handle(fd) {
//         Some(h) => h,
//         None => return usize::MAX, // Invalid file descriptor
//     };

//     let kernel_obj = match task.handle_table.get(handle) {
//         Some(obj) => obj,
//         None => return usize::MAX, // Return -1 on error
//     };

//     let file = match kernel_obj.as_file() {
//         Some(file) => file,
//         None => return usize::MAX, // Not a file object
//     };

//     let metadata = file.metadata()
//         .expect("sys_fstat: Failed to get file metadata");

//     if stat_ptr.is_null() {
//         return usize::MAX; // Return -1 if stat pointer is null
//     }

//     let stat = unsafe { &mut *stat_ptr };

//     *stat = Stat {
//         dev: 0,
//         ino: metadata.file_id as u32,
//         file_type: match metadata.file_type {
//             FileType::Directory => 1, // T_DIR
//             FileType::RegularFile => 2,      // T_FILE
//             FileType::CharDevice(_) => 3, // T_DEVICE
//             FileType::BlockDevice(_) => 3, // T_DEVICE
//             _ => 0, // Unknown type
//         },
//         nlink: 1,
//         size: metadata.size as u64,
//     };

//     0
// }

const AT_STATX_SYNC_TYPE: u32 = 0x6000;
/// Flags of `newfstatat` and `statx`: `AT_SYMLINK_NOFOLLOW`,
/// `AT_NO_AUTOMOUNT`, `AT_EMPTY_PATH` and the synchronization type.
const STAT_AT_FLAGS: u32 = 0x100 | 0x800 | 0x1000 | AT_STATX_SYNC_TYPE;

/// Linux sys_newfstatat implementation for Scarlet VFS v2
///
/// Gets file status relative to a directory file descriptor (dirfd) and path.
/// If dirfd == AT_FDCWD, uses the current working directory as the base.
/// Otherwise, resolves the base directory from the file descriptor.
/// Uses VfsManager::resolve_path_from for safe and efficient path resolution.
///
/// Arguments:
/// - abi: LinuxAbi context
/// - trapframe: Trapframe containing syscall arguments
///
/// Returns:
/// - 0 on success
/// - A negative Linux errno encoded in `usize` on error
pub fn sys_newfstatat(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EIO),
    };
    let dirfd = trapframe.get_arg(0) as i32;
    let pathname_ptr = trapframe.get_arg(1);
    let stat_ptr = trapframe.get_arg(2);
    let flags = trapframe.get_arg(3) as i32;

    // Increment PC to avoid infinite loop if fstatat fails
    trapframe.increment_pc_next(&task);
    if flags as u32 & !STAT_AT_FLAGS != 0 {
        return errno::to_result(errno::EINVAL);
    }

    // Parse path from user space
    let path_str = match parse_c_string_from_userspace(&task, pathname_ptr, MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(_) => return errno::to_result(errno::EFAULT),
    };

    let path_str = remap_shm_path(&path_str);

    // crate::println!(
    //     "sys_newfstatat: dirfd={}, path='{}', flags={:#o}",
    //     dirfd,
    //     path_str,
    //     flags
    // );

    const AT_FDCWD: i32 = -100;
    const AT_SYMLINK_NOFOLLOW: i32 = 0x100;

    const AT_EMPTY_PATH: i32 = 0x1000;
    if path_str.is_empty() && (flags & AT_EMPTY_PATH) != 0 && dirfd != AT_FDCWD {
        let (stat, _) = match stat_from_fd(abi, &task, dirfd as usize) {
            Ok(stat) => stat,
            Err(error) => return errno::to_result(error),
        };
        return write_linux_stat(&task, stat_ptr, &stat)
            .map(|_| 0)
            .unwrap_or_else(errno::to_result);
    }
    let path_str = if path_str.is_empty() && (flags & AT_EMPTY_PATH) != 0 {
        ".".into()
    } else {
        path_str
    };

    // /proc/self/task is intentionally synthetic within the Linux view.
    let vfs_for_proc = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return errno::to_result(errno::EIO),
    };
    let (dirfd, path_str) = if proc_directory_path(abi, &task, dirfd).is_some() {
        match path_at_to_absolute(abi, &task, &vfs_for_proc, dirfd, &path_str) {
            Ok(path) => (-100, path),
            Err(error) => return errno::to_result(error),
        }
    } else {
        (dirfd, path_str)
    };

    // Synthetic /proc and /sys entries answer only paths there.
    let synthetic = path_at_to_absolute(abi, &task, &vfs_for_proc, dirfd, &path_str)
        .ok()
        .filter(|path| super::proc_text::in_synthetic_tree(path));
    if let Some(absolute) = synthetic.as_deref()
        && let Some(stat) =
            super::mount_namespace::path_stat(&task, &absolute, flags & AT_SYMLINK_NOFOLLOW != 0)
    {
        return write_linux_stat(&task, stat_ptr, &stat)
            .map(|_| 0)
            .unwrap_or_else(errno::to_result);
    }
    if let Some(absolute) = synthetic.as_deref()
        && let Some(metadata) = super::proc_fd::task_path_metadata(&task, &absolute)
    {
        let Some(metadata) = metadata else {
            return errno::to_result(errno::ENOENT);
        };
        let statistics = LinuxStat::from_metadata(&metadata);
        return match write_linux_stat(&task, stat_ptr, &statistics) {
            Ok(()) => 0,
            Err(error) => errno::to_result(error),
        };
    }

    if let Some(absolute) = synthetic.as_deref()
        && let Some(metadata) = super::quota::path_metadata(&absolute)
    {
        return write_linux_stat(&task, stat_ptr, &LinuxStat::from_metadata(&metadata))
            .map(|_| 0)
            .unwrap_or_else(errno::to_result);
    }
    if let Some(absolute) = synthetic.as_deref()
        && let Some(metadata) = super::proc_text::path_metadata(&absolute)
    {
        return write_linux_stat(&task, stat_ptr, &LinuxStat::from_metadata(&metadata))
            .map(|_| 0)
            .unwrap_or_else(errno::to_result);
    }

    // Bionic's linker stats /proc/self/exe before loading the main image.
    // lstat still describes the synthetic link itself.
    if let Some(absolute) = synthetic.as_deref()
        && let Some(selector) = proc_exe_selector(&absolute)
    {
        let (statistics, _) =
            match proc_exe_stat(&task, &absolute, selector, flags & AT_SYMLINK_NOFOLLOW != 0) {
                Ok(statistics) => statistics,
                Err(error) => return errno::to_result(error),
            };
        return write_linux_stat(&task, stat_ptr, &statistics)
            .map(|_| 0)
            .unwrap_or_else(errno::to_result);
    }

    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return errno::to_result(errno::EIO),
    };

    // Determine base directory (entry and mount) for path resolution
    use crate::fs::vfs_v2::core::VfsFileObject;

    let (base_entry, base_mount) = if dirfd == AT_FDCWD || path_str.starts_with('/') {
        // Use current working directory as base
        vfs.get_cwd().unwrap_or_else(|| {
            let root_mount = vfs.mount_tree.root_mount.read().clone();
            (root_mount.root.clone(), root_mount)
        })
    } else {
        // Use directory file descriptor as base
        let handle = match abi.get_handle(dirfd as usize) {
            Some(h) => h,
            None => return errno::to_result(errno::EBADF),
        };
        let kernel_obj = match task.handle_table.get(handle) {
            Some(obj) => obj,
            None => return errno::to_result(errno::EBADF),
        };
        let file_obj = match kernel_obj.as_file() {
            Some(f) => f,
            None => return errno::to_result(errno::ENOTDIR),
        };
        let vfs_file_obj = match file_obj.as_any().downcast_ref::<VfsFileObject>() {
            Some(file) => file,
            None => return errno::to_result(errno::ENOTDIR),
        };
        (
            vfs_file_obj.get_vfs_entry().clone(),
            vfs_file_obj.get_mount_point().clone(),
        )
    };

    // Linux lstat must describe the link itself, including dangling links.
    let options = if flags & AT_SYMLINK_NOFOLLOW != 0 {
        crate::fs::vfs_v2::PathResolutionOptions::no_follow()
    } else {
        crate::fs::vfs_v2::PathResolutionOptions::default()
    };
    let (entry, _mount_point) =
        match vfs.resolve_path_from_with_options(&base_entry, &base_mount, &path_str, &options) {
            Ok(resolved) => resolved,
            Err(error) => return errno::to_result(errno::from_fs_error(&error)),
        };
    let node = entry.node();
    let metadata = match node.metadata() {
        Ok(metadata) => metadata,
        Err(error) => return errno::to_result(errno::from_fs_error(&error)),
    };
    let mut statistics = LinuxStat::from_metadata(&metadata);
    if let Err(error) = apply_node_attributes(&mut statistics, &metadata, node.as_ref()) {
        return errno::to_result(error);
    }
    match write_linux_stat(&task, stat_ptr, &statistics) {
        Ok(()) => 0,
        Err(error) => errno::to_result(error),
    }
}

/// Linux sys_statx implementation for Scarlet VFS v2
///
/// Gets extended file status relative to a directory file descriptor (dirfd) and path.
/// If dirfd == AT_FDCWD, uses the current working directory as the base.
/// Supports AT_EMPTY_PATH for file-descriptor based queries.
pub fn sys_statx(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return errno::to_result(errno::EIO),
    };

    let dirfd = trapframe.get_arg(0) as i32;
    let pathname_ptr = trapframe.get_arg(1);
    let flags = trapframe.get_arg(2) as u32;
    let mask = trapframe.get_arg(3) as u32;
    let statx_ptr = trapframe.get_arg(4);

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);

    // The top mask bit is reserved, and both synchronization types at once
    // contradict each other.
    if mask & 0x8000_0000 != 0
        || flags & AT_STATX_SYNC_TYPE == AT_STATX_SYNC_TYPE
        || flags & !STAT_AT_FLAGS != 0
    {
        return errno::to_result(errno::EINVAL);
    }

    const AT_FDCWD: i32 = -100;
    const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
    const AT_EMPTY_PATH: u32 = 0x1000;

    let path_str = match parse_c_string_from_userspace(&task, pathname_ptr, MAX_PATH_LENGTH) {
        Ok(s) => s,
        Err(_) => return errno::to_result(errno::EFAULT),
    };

    let path_str = remap_shm_path(&path_str);
    // crate::println!(
    //     "sys_statx: dirfd={} path='{}' flags={:#x} mask={:#x}",
    //     dirfd,
    //     path_str,
    //     flags,
    //     mask
    // );

    let vfs = match task.vfs.read().clone() {
        Some(v) => v,
        None => return errno::to_result(errno::EIO),
    };

    // The same descriptor metadata backs fstat and statx, including pipes.
    if path_str.is_empty() && (flags & AT_EMPTY_PATH) != 0 && dirfd != AT_FDCWD {
        let (stat, birthtime) = match stat_from_fd(abi, &task, dirfd as usize) {
            Ok(stat) => stat,
            Err(error) => return errno::to_result(error),
        };
        let mut statx = unsafe { core::mem::zeroed::<LinuxStatx>() };
        fill_statx_from_stat(&mut statx, &stat, birthtime, mask);
        return write_linux_statx(&task, statx_ptr, &statx)
            .map(|_| 0)
            .unwrap_or_else(errno::to_result);
    }
    let path_str = if path_str.is_empty() && (flags & AT_EMPTY_PATH) != 0 {
        ".".into()
    } else {
        path_str
    };

    let (dirfd, path_str) = if proc_directory_path(abi, &task, dirfd).is_some() {
        match path_at_to_absolute(abi, &task, &vfs, dirfd, &path_str) {
            Ok(path) => (-100, path),
            Err(error) => return errno::to_result(error),
        }
    } else {
        (dirfd, path_str)
    };

    // Synthetic /proc and /sys entries answer only paths there.
    let synthetic = path_at_to_absolute(abi, &task, &vfs, dirfd, &path_str)
        .ok()
        .filter(|path| super::proc_text::in_synthetic_tree(path));
    if let Some(absolute) = synthetic.as_deref()
        && let Some(stat) =
            super::mount_namespace::path_stat(&task, &absolute, flags & AT_SYMLINK_NOFOLLOW != 0)
    {
        let mut statx = unsafe { core::mem::zeroed::<LinuxStatx>() };
        fill_statx_from_stat(&mut statx, &stat, 0, mask);
        return write_linux_statx(&task, statx_ptr, &statx)
            .map(|_| 0)
            .unwrap_or_else(errno::to_result);
    }
    if let Some(absolute) = synthetic.as_deref()
        && let Some(metadata) = super::proc_fd::task_path_metadata(&task, &absolute)
    {
        let Some(metadata) = metadata else {
            return errno::to_result(errno::ENOENT);
        };
        let mut statx = unsafe { core::mem::zeroed::<LinuxStatx>() };
        fill_statx_from_stat(&mut statx, &LinuxStat::from_metadata(&metadata), 0, mask);
        return write_linux_statx(&task, statx_ptr, &statx)
            .map(|_| 0)
            .unwrap_or_else(errno::to_result);
    }
    if let Some(absolute) = synthetic.as_deref()
        && let Some(metadata) = super::quota::path_metadata(&absolute)
    {
        let mut statx = unsafe { core::mem::zeroed::<LinuxStatx>() };
        fill_statx_from_stat(&mut statx, &LinuxStat::from_metadata(&metadata), 0, mask);
        return write_linux_statx(&task, statx_ptr, &statx)
            .map(|_| 0)
            .unwrap_or_else(errno::to_result);
    }
    if let Some(absolute) = synthetic.as_deref()
        && let Some(metadata) = super::proc_text::path_metadata(&absolute)
    {
        let mut statx = unsafe { core::mem::zeroed::<LinuxStatx>() };
        fill_statx_from_stat(&mut statx, &LinuxStat::from_metadata(&metadata), 0, mask);
        return write_linux_statx(&task, statx_ptr, &statx)
            .map(|_| 0)
            .unwrap_or_else(errno::to_result);
    }

    if let Some(absolute) = synthetic.as_deref()
        && let Some(selector) = proc_exe_selector(&absolute)
    {
        let (stat, birthtime) =
            match proc_exe_stat(&task, &absolute, selector, flags & AT_SYMLINK_NOFOLLOW != 0) {
                Ok(statistics) => statistics,
                Err(error) => return errno::to_result(error),
            };
        let mut statx = unsafe { core::mem::zeroed::<LinuxStatx>() };
        fill_statx_from_stat(&mut statx, &stat, birthtime, mask);
        return write_linux_statx(&task, statx_ptr, &statx)
            .map(|_| 0)
            .unwrap_or_else(errno::to_result);
    }

    // Determine base directory (entry and mount) for path resolution
    use crate::fs::vfs_v2::core::VfsFileObject;

    let (base_entry, base_mount) = if dirfd == AT_FDCWD || path_str.starts_with('/') {
        vfs.get_cwd().unwrap_or_else(|| {
            let root_mount = vfs.mount_tree.root_mount.read().clone();
            (root_mount.root.clone(), root_mount)
        })
    } else {
        let handle = match abi.get_handle(dirfd as usize) {
            Some(h) => h,
            None => return errno::to_result(errno::EBADF),
        };
        let kernel_obj = match task.handle_table.get(handle) {
            Some(obj) => obj,
            None => return errno::to_result(errno::EBADF),
        };
        let file_obj = match kernel_obj.as_file() {
            Some(f) => f,
            None => return errno::to_result(errno::ENOTDIR),
        };
        let vfs_file_obj = match file_obj.as_any().downcast_ref::<VfsFileObject>() {
            Some(vfs_obj) => vfs_obj,
            None => return errno::to_result(errno::ENOTDIR),
        };
        (
            vfs_file_obj.get_vfs_entry().clone(),
            vfs_file_obj.get_mount_point().clone(),
        )
    };

    let options = if flags & AT_SYMLINK_NOFOLLOW != 0 {
        crate::fs::vfs_v2::PathResolutionOptions::no_follow()
    } else {
        crate::fs::vfs_v2::PathResolutionOptions::default()
    };
    let (entry, _mount_point) =
        match vfs.resolve_path_from_with_options(&base_entry, &base_mount, &path_str, &options) {
            Ok(v) => v,
            Err(e) => return errno::to_result(errno::from_fs_error(&e)),
        };

    let node = entry.node();
    let metadata = match node.metadata() {
        Ok(m) => m,
        Err(e) => return errno::to_result(errno::from_fs_error(&e)),
    };

    let mut stat = LinuxStat::from_metadata(&metadata);
    if let Err(error) = apply_node_attributes(&mut stat, &metadata, node.as_ref()) {
        return errno::to_result(error);
    }
    let mut statx = unsafe { core::mem::zeroed::<LinuxStatx>() };
    fill_statx_from_stat(&mut statx, &stat, metadata.created_time, mask);
    // crate::println!(
    //     "sys_statx: path='{}' size={}",
    //     path_str,
    //     metadata.size
    // );
    write_linux_statx(&task, statx_ptr, &statx)
        .map(|_| 0)
        .unwrap_or_else(errno::to_result)
}

#[allow(dead_code)]
pub fn sys_mkdir(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);

    let path_ptr = task
        .vm_manager
        .translate_to_kva(trapframe.get_arg(0))
        .unwrap() as *const u8;
    let path = match get_path_str_v2(path_ptr) {
        Ok(p) => to_absolute_path_v2(&task, &p).unwrap(),
        Err(_) => return usize::MAX, // Invalid path
    };

    // Try to create the directory
    let vfs = task.vfs.read().clone().unwrap();
    match vfs.create_dir(&path) {
        Ok(_) => 0,           // Success
        Err(_) => usize::MAX, // Error
    }
}

#[allow(dead_code)]
pub fn sys_unlink(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);

    let path_ptr = task
        .vm_manager
        .translate_to_kva(trapframe.get_arg(0))
        .unwrap() as *const u8;
    let path = match cstring_to_string(path_ptr, MAX_PATH_LENGTH) {
        Ok((p, _)) => to_absolute_path_v2(&task, &p).unwrap(),
        Err(_) => return usize::MAX, // Invalid path
    };

    // Try to remove the file or directory
    let vfs = task.vfs.read().clone().unwrap();
    match vfs.remove(&path) {
        Ok(_) => 0,           // Success
        Err(_) => usize::MAX, // Error
    }
}

#[allow(dead_code)]
pub fn sys_link(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    trapframe.increment_pc_next(&task);

    let src_path_ptr = task
        .vm_manager
        .translate_to_kva(trapframe.get_arg(0))
        .unwrap() as *const u8;
    let dst_path_ptr = task
        .vm_manager
        .translate_to_kva(trapframe.get_arg(1))
        .unwrap() as *const u8;

    let src_path = match cstring_to_string(src_path_ptr, MAX_PATH_LENGTH) {
        Ok((p, _)) => to_absolute_path_v2(&task, &p).unwrap(),
        Err(_) => return usize::MAX, // Invalid path
    };

    let dst_path = match cstring_to_string(dst_path_ptr, MAX_PATH_LENGTH) {
        Ok((p, _)) => to_absolute_path_v2(&task, &p).unwrap(),
        Err(_) => return usize::MAX, // Invalid path
    };

    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return errno::to_result(errno::EIO),
    };
    match vfs.create_hardlink(&src_path, &dst_path) {
        Ok(_) => 0, // Success
        Err(err) => {
            // Map VFS errors to appropriate errno values for Linux
            errno::to_result(errno::from_fs_error(&err))
        }
    }
}

/// Create an inode-preserving hard link relative to Linux directory fds.
/// Linking an anonymous/unlinked fd via AT_EMPTY_PATH is not supported yet.
pub fn sys_linkat(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EIO),
    };
    trapframe.increment_pc_next(&task);
    const AT_SYMLINK_FOLLOW: usize = 0x400;
    const AT_EMPTY_PATH: usize = 0x1000;
    let flags = trapframe.get_arg(4);
    if flags & !(AT_SYMLINK_FOLLOW | AT_EMPTY_PATH) != 0 {
        return errno::to_result(errno::EINVAL);
    }
    let source = match parse_c_string_from_userspace(&task, trapframe.get_arg(1), MAX_PATH_LENGTH) {
        Ok(path) if path.is_empty() && flags & AT_EMPTY_PATH != 0 => {
            return errno::to_result(errno::EOPNOTSUPP);
        }
        Ok(path) => path,
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    let target = match parse_c_string_from_userspace(&task, trapframe.get_arg(3), MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    let Some(vfs) = task.get_vfs() else {
        return errno::to_result(errno::EIO);
    };
    let source = match path_at_to_absolute(abi, &task, &vfs, trapframe.get_arg(0) as i32, &source) {
        Ok(path) => path,
        Err(error) => return errno::to_result(error),
    };
    let target = match path_at_to_absolute(abi, &task, &vfs, trapframe.get_arg(2) as i32, &target) {
        Ok(path) => path,
        Err(error) => return errno::to_result(error),
    };
    let options = if flags & AT_SYMLINK_FOLLOW != 0 {
        crate::fs::vfs_v2::PathResolutionOptions::default()
    } else {
        crate::fs::vfs_v2::PathResolutionOptions::no_follow()
    };
    match vfs.resolve_path_with_options(&source, &options) {
        Ok((entry, _)) if entry.node().is_directory().unwrap_or(false) => {
            // Problems with the new name come first.
            let no_follow = crate::fs::vfs_v2::PathResolutionOptions::no_follow();
            if vfs.resolve_path_with_options(&target, &no_follow).is_ok() {
                return errno::to_result(errno::EEXIST);
            }
            let parent = target.trim_end_matches('/');
            let parent = &parent[..parent.rfind('/').map_or(0, |slash| slash + 1)];
            if let Err(error) = vfs.resolve_path(if parent.is_empty() { "/" } else { parent }) {
                return errno::to_result(errno::from_fs_error(&error));
            }
            return errno::to_result(errno::EPERM);
        }
        Ok(_) => {}
        Err(error) => return errno::to_result(errno::from_fs_error(&error)),
    }
    match vfs.create_hardlink_with_options(&source, &target, &options) {
        Ok(()) => 0,
        Err(error) => errno::to_result(errno::from_fs_error(&error)),
    }
}

/// Create a symlink in the calling Linux filesystem view. The target is kept
/// verbatim so relative targets retain the directory-relative Linux semantics.
pub fn sys_symlinkat(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EIO),
    };
    trapframe.increment_pc_next(&task);
    let target = match parse_c_string_from_userspace(&task, trapframe.get_arg(0), MAX_PATH_LENGTH) {
        Ok(target) if !target.is_empty() => target,
        Ok(_) => return errno::to_result(errno::ENOENT),
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    let dirfd = trapframe.get_arg(1) as i32;
    let link_path =
        match parse_c_string_from_userspace(&task, trapframe.get_arg(2), MAX_PATH_LENGTH) {
            Ok(path) if !path.is_empty() => path,
            Ok(_) => return errno::to_result(errno::ENOENT),
            Err(_) => return errno::to_result(errno::EFAULT),
        };
    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return errno::to_result(errno::EIO),
    };
    let path = match path_at_to_absolute(abi, &task, &vfs, dirfd, &link_path) {
        Ok(path) => path,
        Err(error) => return errno::to_result(error),
    };
    match vfs.create_symlink(&path, &target) {
        Ok(()) => 0,
        Err(error) => errno::to_result(errno::from_fs_error(&error)),
    }
}

/// VFS v2 helper function for path absolutization using VfsManager
fn to_absolute_path_v2(task: &crate::task::Task, path: &str) -> Result<String, ()> {
    if path.starts_with('/') {
        Ok(path.to_string())
    } else {
        let vfs = task.get_vfs().ok_or(())?;
        Ok(vfs.resolve_path_to_absolute(path))
    }
}

fn proc_directory_path(abi: &LinuxAbi, task: &crate::task::Task, dirfd: i32) -> Option<String> {
    let handle = abi.get_handle(usize::try_from(dirfd).ok()?)?;
    let object = task.handle_table.get(handle)?;
    let file = object.as_file()?;
    super::proc_text::directory_path(file)
        .or_else(|| super::proc_fd::directory_path(file))
        .map(String::from)
}

fn path_at_to_absolute(
    abi: &LinuxAbi,
    task: &crate::task::Task,
    vfs: &crate::fs::VfsManager,
    dirfd: i32,
    path: &str,
) -> Result<String, usize> {
    const AT_FDCWD: i32 = -100;

    if path.is_empty() {
        return Err(errno::ENOENT);
    }
    if path.starts_with('/') {
        return Ok(vfs.resolve_path_to_absolute(path));
    }

    let base_path = if dirfd == AT_FDCWD {
        vfs.get_cwd_path()
    } else if let Some(path) = proc_directory_path(abi, task, dirfd) {
        path
    } else {
        if dirfd < 0 {
            return Err(errno::EBADF);
        }
        let handle = abi.get_handle(dirfd as usize).ok_or(errno::EBADF)?;
        let kernel_object = task.handle_table.get(handle).ok_or(errno::EBADF)?;
        let file = kernel_object.as_file().ok_or(errno::ENOTDIR)?;
        let vfs_file = file
            .as_any()
            .downcast_ref::<crate::fs::vfs_v2::core::VfsFileObject>()
            .ok_or(errno::ENOTDIR)?;
        let entry = vfs_file.get_vfs_entry();
        let metadata = entry
            .node()
            .metadata()
            .map_err(|error| errno::from_fs_error(&error))?;
        if metadata.file_type != FileType::Directory {
            return Err(errno::ENOTDIR);
        }
        vfs.build_absolute_path(entry, vfs_file.get_mount_point())
    };

    let combined = if base_path == "/" {
        alloc::format!("/{}", path)
    } else {
        alloc::format!("{}/{}", base_path, path)
    };
    Ok(vfs.resolve_path_to_absolute(&combined))
}

/// Helper function to replace the missing get_path_str function
/// TODO: This should be moved to a shared helper when VFS v2 provides public API
fn get_path_str_v2(ptr: *const u8) -> Result<String, ()> {
    const MAX_PATH_LENGTH: usize = 1024; // Match the global constant
    cstring_to_string(ptr, MAX_PATH_LENGTH)
        .map(|(s, _)| s)
        .map_err(|_| ())
}

/// Linux ioctl system call implementation
///
/// This system call performs device-specific control operations on file descriptors,
/// similar to the POSIX ioctl system call. It acts as a bridge between Linux ABI
/// and Scarlet's native HandleControl functionality.
///
/// # Arguments
/// - fd: File descriptor
/// - request: Control operation command
/// - arg: Argument for the control operation (often a pointer)
///
/// # Returns
/// - 0 or positive value on success
/// - usize::MAX on error (-1 in Linux)
pub fn sys_ioctl(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let fd = trapframe.get_arg(0) as usize;
    let request = trapframe.get_arg(1) as u32;
    let arg = trapframe.get_arg(2);

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);
    ioctl_for_task(abi, trapframe, &task, fd, request, arg)
}

fn ioctl_for_task(
    abi: &mut LinuxAbi,
    trapframe: &mut Trapframe,
    task: &crate::task::Task,
    fd: usize,
    request: u32,
    arg: usize,
) -> usize {
    const FIONBIO: u32 = 0x5421;
    const FIOASYNC: u32 = 0x5452;

    // Get handle from Linux fd
    let handle = match abi.get_data_handle(fd) {
        Some(h) => h,
        None => return errno::to_result(errno::EBADF),
    };

    // Get the kernel object from the handle table
    let kernel_object = match task.handle_table.get(handle) {
        Some(obj) => obj,
        None => return errno::to_result(errno::EBADF),
    };

    if let Some(result) = crate::abi::linux::device::evdev::ioctl(
        kernel_object.as_kernel_object(),
        task,
        request,
        arg,
    ) {
        return result;
    }
    if matches!(
        kernel_object,
        crate::object::KernelObject::MountNamespace(_)
    ) {
        return if request == 0xb703 {
            0x20000
        } else {
            errno::to_result(errno::ENOTTY)
        };
    }
    if let Some(result) =
        abi.extensions
            .ioctl(abi, task, trapframe, &kernel_object, fd, request, arg)
    {
        return result;
    }
    // Dispatch hypervisor (KVM) ioctls before capability-based routing
    #[cfg(feature = "hypervisor")]
    {
        if let Some(vm) = kernel_object.as_hypervisor_vm_arc() {
            let result = crate::abi::linux::device::kvm::handle_vm_ioctl(request, arg, vm, abi);
            return match result {
                Ok(Some(ret)) => ret,
                Ok(None) => errno::to_result(errno::ENOTTY),
                Err(_) => errno::to_result(errno::EINVAL),
            };
        }
        if let Some(vcpu) = kernel_object.as_hypervisor_vcpu() {
            let result = crate::abi::linux::device::kvm::handle_vcpu_ioctl(
                request, arg, vcpu, abi, trapframe,
            );
            return match result {
                Ok(Some(ret)) => ret,
                Ok(None) => errno::to_result(errno::ENOTTY),
                Err(_) => errno::to_result(errno::EINVAL),
            };
        }
    }

    // Interface queries are answered on any socket, as on Linux.
    #[cfg(feature = "network")]
    if (kernel_object.as_socket().is_some()
        || super::socket::netlink::from_object(&kernel_object).is_some())
        && let Some(result) = super::socket::netlink::interface_ioctl(task, request as usize, arg)
    {
        return result;
    }

    #[cfg(feature = "network")]
    let is_socket = kernel_object.as_socket().is_some();
    #[cfg(not(feature = "network"))]
    let is_socket = false;

    // Signal-driven I/O is recorded but SIGIO is not sent, as with F_SETOWN.
    // nginx sets it on its worker channels, which it reads through epoll.
    #[cfg(feature = "network")]
    if request == FIOASYNC && is_socket {
        let mut bytes = [0u8; 4];
        if crate::library::std::usercopy::copy_from_user(task, arg, &mut bytes).is_err() {
            return errno::to_result(errno::EFAULT);
        }
        let flags = abi.get_file_status_flags(fd).unwrap_or(0);
        let flags = if i32::from_ne_bytes(bytes) != 0 {
            flags | O_ASYNC as u32
        } else {
            flags & !(O_ASYNC as u32)
        };
        if abi.set_file_status_flags(fd, flags).is_err() {
            return errno::to_result(errno::EBADF);
        }
        return 0;
    }

    // FIONBIO is F_SETFL's O_NONBLOCK for any file: nginx sets it on an
    // eventfd.
    if request == FIONBIO && !is_socket {
        let mut bytes = [0u8; 4];
        if crate::library::std::usercopy::copy_from_user(task, arg, &mut bytes).is_err() {
            return errno::to_result(errno::EFAULT);
        }
        let enabled = i32::from_ne_bytes(bytes) != 0;
        let flags = abi.get_file_status_flags(fd).unwrap_or(0);
        let flags = if enabled {
            flags | O_NONBLOCK as u32
        } else {
            flags & !(O_NONBLOCK as u32)
        };
        if abi.set_file_status_flags(fd, flags).is_err() {
            return errno::to_result(errno::EBADF);
        }
        if let Some(selectable) = kernel_object.as_selectable() {
            selectable.set_nonblocking(enabled);
        }
        return 0;
    }

    #[cfg(feature = "network")]
    if request == FIONBIO {
        if let Some(socket) = kernel_object.as_socket() {
            let mut bytes = [0u8; 4];
            if crate::library::std::usercopy::copy_from_user(task, arg, &mut bytes).is_err() {
                return errno::to_result(errno::EFAULT);
            }
            let enabled = i32::from_ne_bytes(bytes) != 0;
            if let Some(selectable) = socket.as_selectable() {
                // read/write consult the Linux status flags when translating
                // WouldBlock. Keep them in sync with the socket, as F_SETFL does.
                let flags = abi.get_file_status_flags(fd).unwrap_or(0);
                let flags = if enabled {
                    flags | O_NONBLOCK as u32
                } else {
                    flags & !(O_NONBLOCK as u32)
                };
                if abi.set_file_status_flags(fd, flags).is_err() {
                    return errno::to_result(errno::EBADF);
                }
                selectable.set_nonblocking(enabled);
                return 0;
            }
            return errno::to_result(errno::ENOTTY);
        }
    }

    // Determine device capabilities for per-device translation
    let mut caps: Option<&'static [DeviceCapability]> = None;
    if let Some(file_obj) = kernel_object.as_file() {
        if let Ok(metadata) = file_obj.metadata() {
            if let FileType::CharDevice(info) = metadata.file_type {
                if let Some(dev) = DeviceManager::get_manager().get_device(info.device_id) {
                    #[cfg(feature = "hypervisor")]
                    if dev.name() == crate::abi::linux::device::kvm::KVM_DEVICE_NAME {
                        let result =
                            crate::abi::linux::device::kvm::handle_system_ioctl(request, arg, abi);
                        return match result {
                            Ok(Some(ret)) => ret,
                            Ok(None) => errno::to_result(errno::ENOTTY),
                            Err(_) => errno::to_result(errno::EINVAL),
                        };
                    }
                    caps = Some(dev.capabilities());
                }
            }
        }
    }

    let device_is_tty = caps
        .map(|caps| caps.iter().any(|c| *c == DeviceCapability::Tty))
        .unwrap_or(false);
    if device_is_tty
        || crate::abi::linux::device::tty::is_tty_ioctl_target(
            request,
            kernel_object.as_kernel_object(),
        )
    {
        match crate::abi::linux::device::tty::handle_ioctl(
            request,
            arg,
            kernel_object.as_kernel_object(),
        ) {
            Ok(Some(ret)) => return ret,
            Ok(None) => {
                // Do NOT pass through unknown TTY ioctls to device-specific control.
                // Return ENOTTY to match Linux behavior and avoid accidental derefs.
                return errno::to_result(errno::ENOTTY);
            }
            Err(_) => return errno::to_result(errno::ENOTTY),
        }
    }

    // Default path: pass-through to ControlOps if available
    let result = match kernel_object.as_control() {
        Some(control_ops) => control_ops.control(request, arg),
        None => Err("Inappropriate ioctl for device"),
    };

    match result {
        Ok(value) => {
            if value >= 0 {
                value as usize
            } else {
                errno::to_result(errno::EINVAL)
            }
        }
        Err(_) => errno::to_result(errno::ENOTTY),
    }
}

/// Linux execve system call implementation
///
/// This system call executes a program specified by the given path, replacing the
/// current process image with a new one. It also allows passing arguments and
/// environment variables to the new program.
///
/// # Arguments
/// - abi: LinuxAbi context
/// - trapframe: Trapframe containing syscall arguments
///
/// # Returns
/// - 0 on success
/// - usize::MAX (Linux -1) on error
pub fn sys_execve(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();

    // Increment PC to avoid infinite loop if execve fails
    trapframe.increment_pc_next(&task);

    // Get arguments from trapframe
    let path_ptr = trapframe.get_arg(0);
    let argv_ptr = trapframe.get_arg(1);
    let envp_ptr = trapframe.get_arg(2);

    // Parse path
    let path_str = match parse_c_string_from_userspace(&task, path_ptr, MAX_PATH_LENGTH) {
        Ok(path) if path.is_empty() => return errno::to_result(errno::ENOENT),
        Ok(path) => match to_absolute_path_v2(&task, &path) {
            Ok(abs_path) => abs_path,
            Err(_) => return errno::to_result(errno::ENOENT),
        },
        Err(crate::library::std::string::StringConversionError::ExceedsMaxLength) => {
            return errno::to_result(errno::ENAMETOOLONG);
        }
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    let path_str = if let Some(selector) = proc_exe_selector(&path_str) {
        match resolve_proc_exe_identity(&task, &path_str, selector) {
            Ok(identity) => identity.path,
            Err(error) => return errno::to_result(error),
        }
    } else {
        path_str
    };

    // Use the loader's limits rather than the smaller native-spawn limits.
    // Both vectors consume one aggregate budget before an image is opened.
    let mut remaining = crate::executor::executor::MAX_EXEC_STRING_BYTES;
    let argv_strings = match super::exec::parse_exec_strings(&task, argv_ptr, &mut remaining) {
        Ok(args) => args,
        Err(error) => return errno::to_result(super::exec::conversion_errno(error)),
    };
    let envp_strings = match super::exec::parse_exec_strings(&task, envp_ptr, &mut remaining) {
        Ok(envs) => envs,
        Err(error) => return errno::to_result(super::exec::conversion_errno(error)),
    };

    // crate::println!(
    //     "sys_execve: path: {}, argv: {:?}, envp: {:?}",
    //     path_str,
    //     argv_strings,
    //     envp_strings
    // );

    // // Debug: Print each argv element individually
    // for (i, arg) in argv_strings.iter().enumerate() {
    //     crate::println!("  argv[{}]: \"{}\" (len={})", i, arg, arg.len());
    //     for (j, byte) in arg.bytes().enumerate() {
    //         if byte < 32 || byte > 126 {
    //             crate::println!("    byte[{}]: 0x{:02x} (non-printable)", j, byte);
    //         }
    //     }
    // }

    // Convert Vec<String> to Vec<&str> for TransparentExecutor
    let argv_refs: Vec<&str> = argv_strings.iter().map(|s| s.as_str()).collect();
    let envp_refs: Vec<&str> = envp_strings.iter().map(|s| s.as_str()).collect();

    // Use TransparentExecutor for cross-ABI execution
    match TransparentExecutor::execute_binary(&path_str, &argv_refs, &envp_refs, &task, trapframe) {
        Ok(_) => {
            crate::task::wake_task_waiters(task.get_id());
            // execve normally should not return on success - the process is replaced
            // However, if ABI module sets trapframe return value and returns here,
            // we should respect that value instead of hardcoding 0
            trapframe.get_return_value()
        }
        // execvp must see ENOENT/ENOTDIR for a missing PATH candidate and
        // continue its search. Bare -1 is EPERM and aborts at the first miss.
        Err(crate::executor::executor::ExecutorError::OpenFailed { error, .. }) => {
            errno::to_result(errno::from_fs_error(&error))
        }
        Err(crate::executor::executor::ExecutorError::ExecutionFailed(reason)) => {
            errno::to_result(match reason.as_str() {
                "argument list too large" => errno::E2BIG,
                "inode execution denied"
                | "execution disabled on mount"
                | "file-derived privilege changes disabled on mount" => errno::EACCES,
                "runtime delegation loop" => errno::ELOOP,
                "exec requires an exclusive single-threaded process" => errno::EBUSY,
                _ => errno::ENOEXEC,
            })
        }
        Err(_) => errno::to_result(errno::ENOEXEC),
    }
}

/// Linux iovec structure for vectored I/O operations
/// This structure matches the Linux kernel's definition for struct iovec
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct IoVec {
    /// Base address of the buffer
    pub iov_base: *mut u8,
    /// Length of the buffer
    pub iov_len: usize,
}

/// Linux sys_fcntl implementation for Scarlet VFS v2
/// Currently provides basic logging of commands to understand usage patterns
///
/// This is a minimal implementation that logs the fcntl commands being used
/// to help understand what functionality needs to be implemented.
const LOG_FCNTL: bool = false;
pub fn sys_fcntl(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let fd = trapframe.get_arg(0) as usize;
    let cmd = trapframe.get_arg(1) as u32;
    let arg = trapframe.get_arg(2);

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);

    let path_only = matches!(cmd, F_DUPFD | F_DUPFD_CLOEXEC | F_GETFD | F_SETFD | F_GETFL);
    let handle = if path_only {
        abi.get_handle(fd)
    } else {
        abi.get_data_handle(fd)
    };
    if handle.is_none() {
        return errno::to_result(errno::EBADF);
    }

    match cmd {
        1031 | 1032 => {
            let Some(handle) = abi.get_handle(fd) else {
                return errno::to_result(errno::EBADF);
            };
            let Some(object) = task.handle_table.get(handle) else {
                return errno::to_result(errno::EBADF);
            };
            let Some(pipe) = object.as_pipe() else {
                return errno::to_result(errno::EINVAL);
            };
            if cmd == 1032 {
                return pipe.buffer_size();
            }
            let requested = arg as i32;
            if requested < 0 {
                return errno::to_result(errno::EINVAL);
            }
            let Some(size) = (requested as usize)
                .max(crate::environment::PAGE_SIZE)
                .checked_next_power_of_two()
            else {
                return errno::to_result(errno::EINVAL);
            };
            // Bound the Linux adapter's unprivileged per-pipe allocation.
            if size > 1024 * 1024 {
                return errno::to_result(errno::EPERM);
            }
            return pipe.resize_buffer(size).unwrap_or_else(|error| {
                errno::to_result(match error {
                    StreamError::InvalidArgument => errno::EBUSY,
                    StreamError::NoSpace => errno::ENOMEM,
                    StreamError::NotSupported => errno::EOPNOTSUPP,
                    _ => errno::EIO,
                })
            });
        }
        1033 | 1034 => {
            // F_ADD_SEALS / F_GET_SEALS apply to the underlying memfd, so
            // duplicated descriptors observe and enforce the same seal set.
            let Some(handle) = abi.get_handle(fd) else {
                return errno::to_result(errno::EBADF);
            };
            let Some(object) = task.handle_table.get_arc_clone(handle) else {
                return errno::to_result(errno::EBADF);
            };
            let Some(file) = object
                .as_file()
                .and_then(|file| file.as_any().downcast_ref::<super::memfd::MemfdFile>())
            else {
                return errno::to_result(errno::EINVAL);
            };
            if cmd == 1034 {
                return file.seals() as usize;
            }
            if abi.get_file_status_flags(fd).unwrap_or(0) & 3 == 0 {
                return errno::to_result(errno::EPERM);
            }
            return match file.add_seals(arg as u32) {
                Ok(()) => 0,
                Err(error) => errno::to_result(stream_error_to_errno(error)),
            };
        }
        F_DUPFD => {
            if abi.get_handle(fd).is_some_and(is_epoll_handle) {
                return duplicate_epoll_fd(abi, fd, arg, false);
            }
            if LOG_FCNTL {
                crate::println!(
                    "[sys_fcntl] F_DUPFD: fd={}, arg={} - NOT IMPLEMENTED",
                    fd,
                    arg
                );
            }
            if fd >= super::MAX_FDS {
                return errno::to_result(errno::EBADF);
            }
            let min_fd = arg as usize;
            if min_fd >= super::MAX_FDS {
                return errno::to_result(errno::EINVAL);
            }
            let old_handle = match abi.get_handle(fd) {
                Some(h) => h,
                None => return errno::to_result(errno::EBADF),
            };
            let (kernel_obj, metadata) = match task.handle_table.clone_for_dup(old_handle) {
                Some(entry) => entry,
                None => return errno::to_result(errno::EBADF),
            };
            let mut new_fd = None;
            for candidate in min_fd..super::MAX_FDS {
                if abi.get_handle(candidate).is_none() {
                    new_fd = Some(candidate);
                    break;
                }
            }
            let new_fd = match new_fd {
                Some(fd) => fd,
                None => return errno::to_result(errno::EMFILE),
            };
            let new_handle = match task.handle_table.insert_with_metadata(kernel_obj, metadata) {
                Ok(handle) => handle,
                Err(_) => return errno::to_result(errno::ENFILE),
            };
            if abi.allocate_specific_fd(new_fd, new_handle as u32).is_err() {
                let _ = task.handle_table.remove(new_handle as u32);
                return errno::to_result(errno::EMFILE);
            }
            if let Some(flags) = abi.get_file_status_flags(fd) {
                let _ = abi.set_file_status_flags(new_fd, flags);
            }
            let _ = abi.set_fd_flags(new_fd, 0);
            return new_fd;
        }
        F_GETFD => {
            return abi
                .get_fd_flags(fd)
                .map(|flags| flags as usize)
                .unwrap_or_else(|| errno::to_result(errno::EBADF));
        }
        F_SETFD => {
            // Set file descriptor flags (IMPLEMENTED)
            if let Some(_handle) = abi.get_handle(fd) {
                match abi.set_fd_flags(fd, arg as u32) {
                    Ok(()) => return 0,
                    Err(_) => return errno::to_result(errno::EBADF),
                }
            } else {
                return errno::to_result(errno::EBADF);
            }
        }
        F_GETFL => {
            return current_file_status_flags(abi, &task, fd)
                .map(|flags| flags as usize)
                .unwrap_or_else(|| errno::to_result(errno::EBADF));
        }
        F_SETFL => {
            let Some(handle) = abi.get_data_handle(fd) else {
                return errno::to_result(errno::EBADF);
            };
            // Linux ignores the access mode and the creation flags here.
            const SETTABLE: u32 = (O_APPEND | O_NONBLOCK | O_ASYNC | O_DIRECT | O_NOATIME) as u32;
            let current = current_file_status_flags(abi, &task, fd).unwrap_or(0);
            let flags = current & !SETTABLE | arg as u32 & SETTABLE;
            if let Some(object) = task.handle_table.get(handle) {
                if let Some(file) = vfs_file(&object) {
                    let append = flags & O_APPEND as u32 != 0;
                    if append && !crate::object::capability::FileObject::supports_append(file) {
                        return errno::to_result(errno::EINVAL);
                    }
                    file.set_append(append);
                }
                // Also propagate O_NONBLOCK to the object-level Selectable.
                if let Some(selectable) = object.as_selectable() {
                    selectable.set_nonblocking(flags & O_NONBLOCK as u32 != 0);
                }
            }
            let _ = abi.set_file_status_flags(fd, flags);
            return 0;
        }
        F_GETLK | F_SETLK | F_SETLKW => return super::record_lock::fcntl(abi, &task, fd, cmd, arg),
        F_SETOWN => {
            if LOG_FCNTL {
                crate::println!(
                    "[sys_fcntl] F_SETOWN: fd={}, owner={} - NOT IMPLEMENTED",
                    fd,
                    arg
                );
            }
            // SIGIO is not sent, so the owner is not kept; signal-driven
            // I/O users such as nginx's channels also read through epoll.
            return 0;
        }
        F_GETOWN => {
            if LOG_FCNTL {
                crate::println!("[sys_fcntl] F_GETOWN: fd={} - NOT IMPLEMENTED", fd);
            }
            return 0;
        }
        F_SETSIG => {
            if LOG_FCNTL {
                crate::println!(
                    "[sys_fcntl] F_SETSIG: fd={}, sig={} - NOT IMPLEMENTED",
                    fd,
                    arg
                );
            }
            // TODO: Implement F_SETSIG
        }
        F_GETSIG => {
            if LOG_FCNTL {
                crate::println!("[sys_fcntl] F_GETSIG: fd={} - NOT IMPLEMENTED", fd);
            }
            // The default, SIGIO.
            return 0;
        }
        F_SETLEASE => {
            if LOG_FCNTL {
                crate::println!(
                    "[sys_fcntl] F_SETLEASE: fd={}, lease_type={} - NOT IMPLEMENTED",
                    fd,
                    arg
                );
            }
            // TODO: Implement F_SETLEASE
        }
        F_GETLEASE => {
            if LOG_FCNTL {
                crate::println!("[sys_fcntl] F_GETLEASE: fd={} - NOT IMPLEMENTED", fd);
            }
            const F_UNLCK: usize = 2;
            return F_UNLCK;
        }
        F_NOTIFY => {
            if LOG_FCNTL {
                crate::println!(
                    "[sys_fcntl] F_NOTIFY: fd={}, events={:#x} - NOT IMPLEMENTED",
                    fd,
                    arg
                );
            }
            // TODO: Implement F_NOTIFY
        }
        F_DUPFD_CLOEXEC => {
            if abi.get_handle(fd).is_some_and(is_epoll_handle) {
                return duplicate_epoll_fd(abi, fd, arg, true);
            }
            if LOG_FCNTL {
                crate::println!(
                    "[sys_fcntl] F_DUPFD_CLOEXEC: fd={}, arg={} - NOT IMPLEMENTED",
                    fd,
                    arg
                );
            }
            if fd >= super::MAX_FDS {
                return errno::to_result(errno::EBADF);
            }
            let min_fd = arg as usize;
            if min_fd >= super::MAX_FDS {
                return errno::to_result(errno::EINVAL);
            }
            let old_handle = match abi.get_handle(fd) {
                Some(h) => h,
                None => return errno::to_result(errno::EBADF),
            };
            let (kernel_obj, metadata) = match task.handle_table.clone_for_dup(old_handle) {
                Some(entry) => entry,
                None => return errno::to_result(errno::EBADF),
            };
            let mut new_fd = None;
            for candidate in min_fd..super::MAX_FDS {
                if abi.get_handle(candidate).is_none() {
                    new_fd = Some(candidate);
                    break;
                }
            }
            let new_fd = match new_fd {
                Some(fd) => fd,
                None => return errno::to_result(errno::EMFILE),
            };
            let new_handle = match task.handle_table.insert_with_metadata(kernel_obj, metadata) {
                Ok(handle) => handle,
                Err(_) => return errno::to_result(errno::ENFILE),
            };
            if abi.allocate_specific_fd(new_fd, new_handle as u32).is_err() {
                let _ = task.handle_table.remove(new_handle as u32);
                return errno::to_result(errno::EMFILE);
            }
            if let Some(flags) = abi.get_file_status_flags(fd) {
                let _ = abi.set_file_status_flags(new_fd, flags);
            }
            let _ = abi.set_fd_flags(new_fd, FD_CLOEXEC);
            return new_fd;
        }
        _ => {
            if LOG_FCNTL {
                crate::println!(
                    "[sys_fcntl] UNKNOWN_CMD: fd={}, cmd={}, arg={:#x} - NOT IMPLEMENTED",
                    fd,
                    cmd,
                    arg
                );
            }
        }
    }

    // Linux answers EINVAL for a command it does not know.
    errno::to_result(errno::EINVAL)
}

/// Linux sys_flock - Apply or remove an advisory lock on an open file
///
/// Apply or remove an advisory lock on the open file specified by fd.
/// This is a simplified implementation that always succeeds.
///
/// Arguments:
/// - abi: LinuxAbi context
/// - trapframe: Trapframe containing syscall arguments
///   - arg0: fd (file descriptor)
///   - arg1: operation (LOCK_SH, LOCK_EX, LOCK_UN, etc.)
///
/// Returns:
/// - 0 on success
/// - usize::MAX (Linux -1) on error
pub fn sys_flock(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return usize::MAX,
    };

    let fd = trapframe.get_arg(0) as i32;
    let operation = trapframe.get_arg(1);

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);

    let Some(handle) = abi.get_data_handle(fd as usize) else {
        return errno::to_result(errno::EBADF);
    };
    // An uncontended blocking request can complete immediately. Actual
    // sleeping is unsupported, so report that only if acquisition contends.
    crate::fs::vfs_v2::file_lock::lock_handle(&task.handle_table, handle as usize, operation | 4)
        .map(|_| 0)
        .unwrap_or_else(|error| {
            errno::to_result(if error as usize == errno::EAGAIN && operation & 4 == 0 {
                errno::EOPNOTSUPP
            } else {
                error as usize
            })
        })
}

/// Linux sys_fallocate - Manipulate file space
///
/// This is used by glib/Wayland to extend shared memory file size.
/// When mode is 0 (default), it extends the file to at least offset + len.
///
/// Arguments:
/// - fd: File descriptor
/// - mode: Operation mode (0 = allocate, FALLOC_FL_KEEP_SIZE, etc.)
/// - offset: Starting offset
/// - len: Length of the allocation
///
/// Returns:
/// - 0 on success
/// - negative errno on failure
pub fn sys_fallocate(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    use super::errno;

    const FALLOC_FL_KEEP_SIZE: i32 = 0x01;

    let task = match mytask() {
        Some(t) => t,
        None => return errno::to_result(errno::EFAULT),
    };

    let fd = trapframe.get_arg(0) as usize;
    let mode = trapframe.get_arg(1) as i32;
    let offset = trapframe.get_arg(2) as i64;
    let len = trapframe.get_arg(3) as i64;

    trapframe.increment_pc_next(&task);

    let handle = match abi.get_data_handle(fd) {
        Some(h) => h,
        None => return errno::to_result(errno::EBADF),
    };
    if offset < 0 || len <= 0 {
        return errno::to_result(errno::EINVAL);
    }
    if mode & !FALLOC_FL_KEEP_SIZE != 0 {
        return errno::to_result(errno::EOPNOTSUPP);
    }
    let Some(end) = (offset as u64).checked_add(len as u64) else {
        return errno::to_result(errno::EFBIG);
    };
    if let Err(error) = io_handle(abi, &task, fd, true) {
        return errno::to_result(error);
    }

    let kernel_obj = match task.handle_table.get(handle) {
        Some(obj) => obj,
        None => return errno::to_result(errno::EBADF),
    };

    // Handle SharedMemory (memfd)
    if let Some(shared_memory) = kernel_obj.as_shared_memory() {
        let Ok(new_size) = usize::try_from(end) else {
            return errno::to_result(errno::EFBIG);
        };
        let current_size = shared_memory.size();

        // If mode doesn't have KEEP_SIZE, extend the file
        if (mode & FALLOC_FL_KEEP_SIZE) == 0 && new_size > current_size {
            if let Err(_e) = shared_memory.resize(new_size) {
                return errno::to_result(errno::ENOSPC);
            }
        }

        return 0;
    }

    // Regular-file storage is sparse today. Extending EOF gives mmap users
    // the requested range; KEEP_SIZE needs real block reservation, which the
    // filesystem cannot provide yet.
    if kernel_obj.as_pipe().is_some() {
        return errno::to_result(errno::ESPIPE);
    }
    let Some(file) = kernel_obj.as_file() else {
        return errno::to_result(errno::ENODEV);
    };
    if mode == FALLOC_FL_KEEP_SIZE {
        return errno::to_result(errno::EOPNOTSUPP);
    }
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(err) => return errno::to_result(stream_error_to_errno(err)),
    };
    match metadata.file_type {
        FileType::RegularFile => {}
        FileType::Directory => return errno::to_result(errno::EISDIR),
        _ => return errno::to_result(errno::ENODEV),
    }
    if end <= metadata.size as u64 {
        return 0;
    }
    match file.truncate(end) {
        Ok(()) => 0,
        Err(err) => errno::to_result(stream_error_to_errno(err)),
    }
}

// linux_dirent64 records use a 19-byte header and 8-byte record alignment.
const LINUX_DIRENT64_MAX_SIZE: usize = 280;

fn encode_linux_dirent64(
    entry: &DirectoryEntry,
    next_offset: i64,
) -> ([u8; LINUX_DIRENT64_MAX_SIZE], usize) {
    let mut bytes = [0u8; LINUX_DIRENT64_MAX_SIZE];
    let name_len = entry.name_len as usize;
    let record_len = (19 + name_len + 1 + 7) & !7;
    bytes[..8].copy_from_slice(&entry.file_id.to_ne_bytes());
    bytes[8..16].copy_from_slice(&next_offset.to_ne_bytes());
    bytes[16..18].copy_from_slice(&(record_len as u16).to_ne_bytes());
    // Scarlet's FileType discriminants differ from Linux DT_* values.
    bytes[18] = match entry.file_type {
        0 => 8,  // DT_REG
        1 => 4,  // DT_DIR
        2 => 10, // DT_LNK
        3 => 2,  // DT_CHR
        4 => 6,  // DT_BLK
        5 => 1,  // DT_FIFO
        6 => 12, // DT_SOCK
        _ => 0,  // DT_UNKNOWN
    };
    bytes[19..19 + name_len].copy_from_slice(&entry.name[..name_len]);
    (bytes, record_len)
}

fn read_linux_dirents_to_user(
    stream: &dyn crate::object::capability::stream::StreamOps,
    task: &crate::task::Task,
    user_address: usize,
    buffer_size: usize,
) -> Result<usize, usize> {
    // Reserve enough room before consuming a native directory entry.
    if buffer_size < LINUX_DIRENT64_MAX_SIZE {
        return Err(errno::EINVAL);
    }
    user_address.checked_add(buffer_size).ok_or(errno::EFAULT)?;
    let mut dir_buffer = [0u8; core::mem::size_of::<DirectoryEntry>()];
    let mut written = 0;
    let mut next_offset = 1;
    while buffer_size - written >= LINUX_DIRENT64_MAX_SIZE {
        match stream.read(&mut dir_buffer) {
            Ok(0) | Err(StreamError::EndOfStream) => break,
            Ok(n) if n == dir_buffer.len() => {
                let entry = DirectoryEntry::parse(&dir_buffer).ok_or(errno::EIO)?;
                let (bytes, length) = encode_linux_dirent64(&entry, next_offset);
                // A libc DIR buffer can span unrelated physical pages. Never
                // advance a kernel alias obtained from only its first page.
                if copy_to_user_pagewise(user_address + written, &bytes[..length], task) != length {
                    return if written == 0 {
                        Err(errno::EFAULT)
                    } else {
                        Ok(written)
                    };
                }
                written += length;
                next_offset += 1;
            }
            Ok(_) => {
                return if written == 0 {
                    Err(errno::EIO)
                } else {
                    Ok(written)
                };
            }
            Err(error) => {
                return if written == 0 {
                    Err(stream_error_to_errno(error))
                } else {
                    Ok(written)
                };
            }
        }
    }
    Ok(written)
}

/// getdents64 syscall implementation
pub fn sys_getdents64(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let fd = trapframe.get_arg(0);
    let buf_ptr = trapframe.get_arg(1);
    let buf_size = trapframe.get_arg(2);
    trapframe.increment_pc_next(&task);

    let Some(handle) = abi.get_data_handle(fd) else {
        return errno::to_result(errno::EBADF);
    };
    let Some(object) = task.handle_table.get(handle) else {
        return errno::to_result(errno::EBADF);
    };
    let Some(file) = object.as_file() else {
        return errno::to_result(errno::ENOTDIR);
    };
    match file.metadata() {
        Ok(metadata) if matches!(metadata.file_type, FileType::Directory) => {}
        Ok(_) => return errno::to_result(errno::ENOTDIR),
        Err(error) => return errno::to_result(stream_error_to_errno(error)),
    }
    read_linux_dirents_to_user(file, &task, buf_ptr, buf_size).unwrap_or_else(errno::to_result)
}

/// Linux readv system call implementation
///
/// This system call reads data into multiple buffers (iovec) in a single call.
///
/// # Arguments
/// - fd: File descriptor
/// - iovec: Array of iovec structures
/// - iovcnt: Number of elements in the array
///
/// # Returns
/// - On success: number of bytes read
/// - On error: usize::MAX
pub fn sys_readv(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    sys_vectored_io(abi, trapframe, true)
}

// Neither iovec metadata nor its buffers need physically contiguous pages.
// Gather/scatter through one bounded kernel buffer, keeping small pipe writes
// atomic and allowing legal short I/O for requests larger than the bound.
fn sys_vectored_io(abi: &mut LinuxAbi, trapframe: &mut Trapframe, reading: bool) -> usize {
    use crate::object::capability::memory_mapping::AccessOp;
    use crate::object::capability::selectable::ReadyInterest;
    const IOV_MAX: usize = 1024;
    const MAX_TRANSFER: usize = 1024 * 1024;
    let task = mytask().unwrap();
    let fd = trapframe.get_arg(0);
    let address = trapframe.get_arg(1);
    let count = trapframe.get_arg(2);
    trapframe.increment_pc_next(&task);
    if count > IOV_MAX {
        return errno::to_result(errno::EINVAL);
    }
    let handle = match io_handle(abi, &task, fd, !reading) {
        Ok(handle) => handle,
        Err(error) => return errno::to_result(error),
    };
    let object = match task.handle_table.get(handle) {
        Some(object) => object,
        None => return errno::to_result(errno::EBADF),
    };
    if object
        .as_file()
        .and_then(|file| file.metadata().ok())
        .is_some_and(|metadata| matches!(metadata.file_type, FileType::Directory))
    {
        return errno::to_result(errno::EISDIR);
    }
    let stream = match object.as_stream() {
        Some(stream) => stream,
        None => return errno::to_result(errno::EINVAL),
    };
    let mut vectors = Vec::new();
    if vectors.try_reserve_exact(count).is_err() {
        return errno::to_result(errno::ENOMEM);
    }
    let mut total = 0usize;
    for index in 0..count {
        let Some(element) = index
            .checked_mul(16)
            .and_then(|offset| address.checked_add(offset))
        else {
            return errno::to_result(errno::EFAULT);
        };
        let mut bytes = [0u8; 16];
        if copy_from_user_pagewise(&mut bytes, element, &task) != bytes.len() {
            return errno::to_result(errno::EFAULT);
        }
        let base = usize::from_ne_bytes(bytes[..8].try_into().unwrap());
        let length = usize::from_ne_bytes(bytes[8..].try_into().unwrap());
        let Some(next) = total
            .checked_add(length)
            .filter(|value| *value <= isize::MAX as usize)
        else {
            return errno::to_result(errno::EINVAL);
        };
        if length != 0 && base.checked_add(length - 1).is_none() {
            return errno::to_result(errno::EFAULT);
        }
        vectors.push((base, length));
        total = next;
    }
    if reading {
        if let Some(result) = super::log::readv_to_user(&object, &task, trapframe, &vectors, total)
        {
            return result;
        }
    } else if let Some(result) = super::log::writev_from_user(&object, &task, &vectors, total) {
        return result;
    }
    #[cfg(feature = "network")]
    if !reading
        && object
            .as_socket()
            .and_then(crate::network::local::LocalSocket::from_socket_object)
            .is_some_and(|socket| socket.is_datagram())
        && total > crate::network::local::MAX_DATAGRAM_BYTES
    {
        return errno::to_result(errno::EMSGSIZE);
    }
    let length = total.min(MAX_TRANSFER);
    if length == 0 {
        return 0;
    }
    // Resolve every page in the transfer prefix before consuming stream bytes.
    let mut remaining = length;
    let access = if reading {
        AccessOp::Store
    } else {
        AccessOp::Load
    };
    #[cfg(feature = "unikernel")]
    let direct_buffers = task.uses_direct_kernel_buffers();
    #[cfg(not(feature = "unikernel"))]
    let direct_buffers = false;
    if !direct_buffers {
        for &(base, vector_length) in &vectors {
            let mut offset = 0;
            let limit = vector_length.min(remaining);
            while offset < limit {
                let cursor = base + offset;
                if task
                    .vm_manager
                    .translate_to_phys_with_access(cursor, access)
                    .is_none()
                {
                    return errno::to_result(errno::EFAULT);
                }
                offset += (crate::environment::PAGE_SIZE
                    - (cursor & (crate::environment::PAGE_SIZE - 1)))
                    .min(limit - offset);
            }
            remaining -= limit;
            if remaining == 0 {
                break;
            }
        }
    }
    let mut buffer = Vec::new();
    if buffer.try_reserve_exact(length).is_err() {
        return errno::to_result(errno::ENOMEM);
    }
    buffer.resize(length, 0);
    if !reading {
        let mut offset = 0;
        for &(base, vector_length) in &vectors {
            let part = vector_length.min(length - offset);
            if copy_from_user_pagewise(&mut buffer[offset..offset + part], base, &task) != part {
                return errno::to_result(errno::EFAULT);
            }
            offset += part;
            if offset == length {
                break;
            }
        }
    }
    #[cfg(feature = "network")]
    if !reading {
        if let Some(local) = object
            .as_socket()
            .and_then(crate::network::local::LocalSocket::from_socket_object)
            .filter(|socket| socket.is_datagram())
        {
            let nonblocking = current_file_status_flags(abi, &task, fd)
                .is_some_and(|flags| flags as i32 & O_NONBLOCK != 0);
            return local
                .send_datagram(
                    buffer,
                    Vec::new(),
                    &crate::network::SocketAddress::Unspecified,
                    nonblocking,
                )
                .map_or_else(
                    |error| {
                        errno::to_result(crate::network::socket::socket_io_error_to_native_errno(
                            &error,
                        ) as usize)
                    },
                    |n| n,
                );
        }
    }
    let nonblocking = current_file_status_flags(abi, &task, fd)
        .is_some_and(|flags| flags as i32 & O_NONBLOCK != 0);
    let transferred = loop {
        let result = if reading {
            stream.read(&mut buffer)
        } else {
            stream.write(&buffer)
        };
        match result {
            Ok(amount) => break amount.min(length),
            Err(StreamError::EndOfStream) if reading => return 0,
            Err(StreamError::WouldBlock) if !nonblocking => {
                let Some(selectable) = object.as_selectable() else {
                    return errno::to_result(errno::EAGAIN);
                };
                let interest = if reading {
                    ReadyInterest::read()
                } else {
                    ReadyInterest::write()
                };
                if linux_poll_interrupted(abi, &task) {
                    return errno::to_result(errno::EINTR);
                }
                if selectable.wait_until_ready(interest, trapframe, None, 0)
                    == crate::object::capability::selectable::SelectWaitOutcome::Interrupted
                {
                    return errno::to_result(errno::EINTR);
                }
                if linux_poll_interrupted(abi, &task) {
                    return errno::to_result(errno::EINTR);
                }
            }
            Err(error) => return errno::to_result(stream_error_to_errno(error)),
        }
    };
    if reading {
        let mut offset = 0;
        for &(base, vector_length) in &vectors {
            let part = vector_length.min(transferred - offset);
            let copied = copy_to_user_pagewise(base, &buffer[offset..offset + part], &task);
            offset += copied;
            if copied != part {
                return if offset == 0 {
                    errno::to_result(errno::EFAULT)
                } else {
                    offset
                };
            }
            if offset == transferred {
                break;
            }
        }
    }
    transferred
}

/// Linux sys_fsync system call implementation
/// Synchronize a file's in-core state with storage device
///
/// Arguments:
/// - fd: File descriptor to synchronize
///
/// Returns:
/// - 0 on success
/// - usize::MAX on error
pub fn sys_fsync(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let fd = trapframe.get_arg(0) as usize;
    trapframe.increment_pc_next(&task);

    let handle = match abi.get_data_handle(fd) {
        Some(handle) => handle,
        None => return errno::to_result(errno::EBADF),
    };

    let kernel_obj = match task.handle_table.get(handle) {
        Some(object) => object,
        None => return errno::to_result(errno::EBADF),
    };

    let file = match kernel_obj.as_file() {
        Some(file) => file,
        None => return errno::to_result(errno::EINVAL),
    };

    match file.sync() {
        Ok(()) => {
            log_mozc_ipc_file(file, "fsync", 0);
            0
        }
        Err(_) => errno::to_result(errno::EIO),
    }
}

fn set_node_owner(
    node: &dyn crate::fs::vfs_v2::core::VfsNode,
    owner: usize,
    group: usize,
) -> Result<(), usize> {
    use crate::shield::identity::{Group, Principal};
    if node.owner_identity().is_some() {
        node.set_owner_identity(
            (owner as u32 != u32::MAX).then_some(Principal(owner as u32)),
            (group as u32 != u32::MAX).then_some(Group(group as u32)),
        )
        .map_err(|error| errno::from_fs_error(&error))
    } else {
        fixed_root_ownership(owner, group)
    }
}
/// Backends without native ownership storage retain their root-only view.
fn fixed_root_ownership(owner: usize, group: usize) -> Result<(), usize> {
    if [owner as u32, group as u32]
        .iter()
        .all(|id| *id == 0 || *id == u32::MAX)
    {
        Ok(())
    } else {
        Err(errno::EOPNOTSUPP)
    }
}
fn owner_node_from_fd(
    task: &crate::task::Task,
    abi: &LinuxAbi,
    fd: usize,
) -> Result<
    Option<(
        alloc::sync::Arc<dyn crate::fs::vfs_v2::core::VfsNode>,
        alloc::sync::Arc<crate::fs::vfs_v2::mount_tree::MountPoint>,
    )>,
    usize,
> {
    let object = abi
        .get_handle(fd)
        .and_then(|handle| task.handle_table.get(handle))
        .ok_or(errno::EBADF)?;
    let file = object.as_file().ok_or(errno::EINVAL)?;
    Ok(file
        .as_any()
        .downcast_ref::<crate::fs::vfs_v2::core::VfsFileObject>()
        .map(|file| (file.get_vfs_entry().node(), file.get_mount_point().clone())))
}
pub fn sys_fchownat(abi: &mut LinuxAbi, tf: &mut Trapframe) -> usize {
    let Some(task) = mytask() else {
        return errno::to_result(errno::EIO);
    };
    let [dirfd, address, owner, group, flags] = [
        tf.get_arg(0),
        tf.get_arg(1),
        tf.get_arg(2),
        tf.get_arg(3),
        tf.get_arg(4),
    ];
    tf.increment_pc_next(&task);
    (|| {
        if flags & !(0x100 | 0x1000) != 0 {
            return Err(errno::EINVAL);
        }
        let path = parse_c_string_from_userspace(&task, address, MAX_PATH_LENGTH)
            .map_err(|_| errno::EFAULT)?;
        let vfs = task.get_vfs().ok_or(errno::EIO)?;
        let (node, mount) = if path.is_empty() && flags & 0x1000 != 0 && dirfd as i32 != -100 {
            owner_node_from_fd(&task, abi, dirfd)?.ok_or(errno::EOPNOTSUPP)?
        } else {
            let path = if path.is_empty() && flags & 0x1000 != 0 {
                vfs.get_cwd_path()
            } else {
                path_at_to_absolute(abi, &task, &vfs, dirfd as i32, &path)?
            };
            vfs.resolve_path_with_options(
                &path,
                &crate::fs::vfs_v2::PathResolutionOptions {
                    no_follow: flags & 0x100 != 0,
                },
            )
            .map(|(entry, mount)| (entry.node(), mount))
            .map_err(|error| errno::from_fs_error(&error))?
        };
        if !mount.restrictions.allows_writes() {
            return Err(errno::EROFS);
        }
        set_node_owner(node.as_ref(), owner, group).map(|_| 0)
    })()
    .unwrap_or_else(errno::to_result)
}
pub fn sys_fchown(abi: &mut LinuxAbi, tf: &mut Trapframe) -> usize {
    let Some(task) = mytask() else {
        return errno::to_result(errno::EIO);
    };
    let fd = tf.get_arg(0);
    let owner = tf.get_arg(1);
    let group = tf.get_arg(2);
    tf.increment_pc_next(&task);
    (|| {
        match owner_node_from_fd(
            &task,
            abi,
            abi.get_data_handle(fd).map(|_| fd).ok_or(errno::EBADF)?,
        )? {
            Some((_, mount)) if !mount.restrictions.allows_writes() => Err(errno::EROFS),
            Some((node, _)) => set_node_owner(node.as_ref(), owner, group),
            None => fixed_root_ownership(owner, group),
        }
        .map(|_| 0)
    })()
    .unwrap_or_else(errno::to_result)
}

/// fadvise64 is advisory; validate its arguments and preserve the file.
pub fn sys_fadvise64(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let Some(task) = mytask() else {
        return errno::to_result(errno::EIO);
    };
    let fd = trapframe.get_arg(0);
    let offset = trapframe.get_arg(1) as i64;
    let length = trapframe.get_arg(2) as i64;
    let advice = trapframe.get_arg(3);
    trapframe.increment_pc_next(&task);
    if offset < 0 || length < 0 || advice > 5 {
        return errno::to_result(errno::EINVAL);
    }
    let Some(handle) = abi.get_data_handle(fd) else {
        return errno::to_result(errno::EBADF);
    };
    if !task
        .handle_table
        .get(handle)
        .is_some_and(|object| object.as_file().is_some())
    {
        return errno::to_result(errno::EBADF);
    }
    0
}

/// Linux sys_ftruncate implementation
///
/// Truncate a file to a specified length using a file descriptor.
///
/// Arguments:
/// - fd: File descriptor to truncate
/// - length: New file length
///
/// Returns:
/// - 0 on success
/// - negative errno on failure
pub fn sys_ftruncate(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return errno::to_result(errno::EFAULT),
    };

    let fd = trapframe.get_arg(0) as usize;
    let length = trapframe.get_arg(1) as i64;

    trapframe.increment_pc_next(&task);

    if length < 0 {
        crate::println!(
            "sys_ftruncate: invalid negative length fd={} len={}",
            fd,
            length
        );
        return errno::to_result(errno::EINVAL);
    }

    let handle = match abi.get_data_handle(fd) {
        Some(h) => h,
        None => return errno::to_result(errno::EBADF),
    };

    let kernel_obj = match task.handle_table.get(handle) {
        Some(obj) => obj,
        None => return errno::to_result(errno::EBADF),
    };

    if let Some(shared_memory) = kernel_obj.as_shared_memory() {
        let old_size = shared_memory.size();
        // crate::println!(
        //     "sys_ftruncate: shared memory fd={} old_size={} len={}",
        //     fd,
        //     old_size,
        //     length
        // );
        if let Err(err) = shared_memory.resize(length as usize) {
            crate::println!(
                "sys_ftruncate: shared memory resize failed fd={} old_size={} len={} err={}",
                fd,
                old_size,
                length,
                err
            );
            return errno::to_result(errno::ENOSPC);
        }
        return 0;
    }

    let file_obj = match kernel_obj.as_file() {
        Some(f) => f,
        None => {
            let kind = kernel_obj.type_name();
            crate::println!(
                "sys_ftruncate: fd={} kind={} is not truncatable len={}",
                fd,
                kind,
                length
            );
            return errno::to_result(errno::EINVAL);
        }
    };

    match file_obj.truncate(length as u64) {
        Ok(()) => 0,
        Err(err) => errno::to_result(stream_error_to_errno(err)),
    }
}

const ACCESS_AT_SYMLINK_NOFOLLOW: i32 = 0x100;
const ACCESS_AT_EACCESS: i32 = 0x200;
const ACCESS_AT_EMPTY_PATH: i32 = 0x1000;

fn validate_access_arguments(mode: i32, flags: i32) -> Result<(), usize> {
    if mode & !7 != 0
        || flags & !(ACCESS_AT_SYMLINK_NOFOLLOW | ACCESS_AT_EACCESS | ACCESS_AT_EMPTY_PATH) != 0
    {
        return Err(errno::EINVAL);
    }
    Ok(())
}

fn linux_access_metadata(
    metadata: &crate::fs::FileMetadata,
    read_only: bool,
    mode: i32,
) -> Result<(), usize> {
    crate::shield::access::check_metadata(metadata, mode as u32)
        .map_err(|error| errno::from_fs_error(&error))?;
    if mode & 2 != 0 && read_only {
        return Err(errno::EROFS);
    }
    if mode & 1 != 0
        && metadata.file_type == FileType::RegularFile
        && !metadata.permissions.executable()
    {
        return Err(errno::EACCES);
    }
    Ok(())
}

fn linux_access_path(
    vfs: &crate::fs::VfsManager,
    path: &str,
    mode: i32,
    flags: i32,
) -> Result<(), usize> {
    validate_access_arguments(mode, flags)?;
    if path.is_empty() {
        return Err(errno::ENOENT);
    }
    if let Some(metadata) = super::proc_text::path_metadata(path) {
        if let Some(caller) = crate::task::mytask() {
            if let Some(access) = super::oom::access(&caller, path, mode) {
                return access;
            }
        }
        return linux_access_metadata(&metadata, true, mode);
    }
    if let Some(metadata) = super::quota::path_metadata(path) {
        return linux_access_metadata(&metadata, false, mode);
    }
    let options = crate::fs::vfs_v2::manager::PathResolutionOptions {
        no_follow: flags & ACCESS_AT_SYMLINK_NOFOLLOW != 0,
    };
    let (entry, mount) = vfs
        .resolve_path_with_options(path, &options)
        .map_err(|error| errno::from_fs_error(&error))?;
    let node = entry.node();
    linux_access_node(node.as_ref(), &mount, mode)
}

fn linux_access_node(
    node: &dyn crate::fs::vfs_v2::core::VfsNode,
    mount: &crate::fs::vfs_v2::mount_tree::MountPoint,
    mode: i32,
) -> Result<(), usize> {
    crate::shield::access::check(node, mode as u32).map_err(|e| errno::from_fs_error(&e))?;
    if mode & 2 != 0
        && (node
            .filesystem()
            .and_then(|fs| fs.upgrade())
            .is_some_and(|fs| fs.is_read_only())
            || !mount.restrictions.allows_writes()
                && node.file_type().is_ok_and(|kind| {
                    matches!(
                        kind,
                        crate::fs::FileType::RegularFile
                            | crate::fs::FileType::Directory
                            | crate::fs::FileType::SymbolicLink(_)
                    )
                }))
    {
        return Err(errno::EROFS);
    }
    let metadata = node.metadata().map_err(|e| errno::from_fs_error(&e))?;
    if metadata.permissions.inode().is_none() {
        return linux_access_metadata(&metadata, false, mode);
    }
    Ok(())
}

fn faccessat(abi: &LinuxAbi, trapframe: &mut Trapframe, flags: i32) -> usize {
    let Some(task) = mytask() else {
        return errno::to_result(errno::EIO);
    };
    trapframe.increment_pc_next(&task);
    let dirfd = trapframe.get_arg(0) as i32;
    let mode = trapframe.get_arg(2) as i32;
    if let Err(error) = validate_access_arguments(mode, flags) {
        return errno::to_result(error);
    }
    let path = match parse_c_string_from_userspace(&task, trapframe.get_arg(1), MAX_PATH_LENGTH) {
        Ok(path) => remap_shm_path(&path),
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    let Some(vfs) = task.get_vfs() else {
        return errno::to_result(errno::EIO);
    };
    if path.is_empty() && flags & ACCESS_AT_EMPTY_PATH != 0 {
        if dirfd == -100 {
            return linux_access_path(&vfs, &vfs.get_cwd_path(), mode, flags)
                .err()
                .map_or(0, errno::to_result);
        }
        let Some(handle) = abi.get_handle(dirfd as usize) else {
            return errno::to_result(errno::EBADF);
        };
        let Some(object) = task.handle_table.get(handle) else {
            return errno::to_result(errno::EBADF);
        };
        let Some(file) = object.as_file() else {
            return errno::to_result(errno::EBADF);
        };
        let metadata = match file.metadata() {
            Ok(metadata) => metadata,
            Err(_) => return errno::to_result(errno::EIO),
        };
        if let Some(file) = file
            .as_any()
            .downcast_ref::<crate::fs::vfs_v2::core::VfsFileObject>()
        {
            return linux_access_node(
                file.get_vfs_entry().node().as_ref(),
                file.get_mount_point(),
                mode,
            )
            .err()
            .map_or(0, errno::to_result);
        }
        return linux_access_metadata(&metadata, false, mode)
            .err()
            .map_or(0, errno::to_result);
    }
    let path = match path_at_to_absolute(abi, &task, &vfs, dirfd, &path) {
        Ok(path) => path,
        Err(error) => return errno::to_result(error),
    };
    if let Some(metadata) = super::proc_fd::task_path_metadata(&task, &path) {
        if let Err(error) = validate_access_arguments(mode, flags) {
            return errno::to_result(error);
        }
        let Some(metadata) = metadata else {
            return errno::to_result(errno::ENOENT);
        };
        return linux_access_metadata(&metadata, false, mode)
            .err()
            .map_or(0, errno::to_result);
    }
    linux_access_path(&vfs, &path, mode, flags)
        .err()
        .map_or(0, errno::to_result)
}

/// Check a path in the process's Linux ABI filesystem view.
pub fn sys_faccessat(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    faccessat(abi, trapframe, 0)
}

/// Check a path with Linux faccessat2 flags, including descriptor-relative paths.
pub fn sys_faccessat2(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let flags = trapframe.get_arg(3) as i32;
    faccessat(abi, trapframe, flags)
}

/// Linux sys_mkdirat implementation
///
/// Currently supports only AT_FDCWD (current working directory) as dirfd.
///
/// Create a node only for an endpoint already exposed in this View.
pub fn sys_mknodat(abi: &mut LinuxAbi, frame: &mut Trapframe) -> usize {
    let Some(task) = mytask() else {
        return errno::to_result(errno::ESRCH);
    };
    let dirfd = frame.get_arg(0) as i32;
    let path = frame.get_arg(1);
    let mode = frame.get_arg(2) as u32;
    let device = frame.get_arg(3);
    frame.increment_pc_next(&task);
    (|| -> Result<usize, usize> {
        let kind = match mode & 0o170000 {
            0 | 0o100000 => None,
            0o020000 => Some(crate::device::DeviceType::Char),
            0o060000 => Some(crate::device::DeviceType::Block),
            0o040000 => return Err(errno::EPERM),
            // Named pipes and socket nodes are not implemented.
            0o010000 | 0o140000 => return Err(errno::EOPNOTSUPP),
            _ => return Err(errno::EINVAL),
        };
        let path = parse_c_string_from_userspace(&task, path, MAX_PATH_LENGTH)
            .map_err(|_| errno::EFAULT)?;
        let view = task.get_vfs().ok_or(errno::EIO)?;
        let path = path_at_to_absolute(abi, &task, &view, dirfd, &path)?;
        if view
            .resolve_path_with_options(
                &path,
                &crate::fs::vfs_v2::PathResolutionOptions::no_follow(),
            )
            .is_ok()
        {
            return Err(errno::EEXIST);
        }
        let Some(kind) = kind else {
            return view
                .create_file_with_mode(&path, FileType::RegularFile, mode & !abi.umask & 0o7777)
                .map(|()| 0)
                .map_err(|error| errno::from_fs_error(&error));
        };
        if !task
            .credentials
            .read()
            .permits(crate::shield::identity::MANAGE_DEVICES)
        {
            return Err(errno::EPERM);
        }
        let endpoint = DeviceManager::get_manager()
            .endpoint_snapshot()
            .0
            .into_iter()
            .find(|endpoint| {
                endpoint.id == device
                    && endpoint.kind == kind
                    && super::socket::uevent::visible(&view, endpoint)
            })
            .ok_or(errno::ENODEV)?;
        let device_info = crate::fs::DeviceFileInfo {
            device_id: endpoint.id,
            device_type: endpoint.kind,
        };
        let file_type = if kind == crate::device::DeviceType::Char {
            FileType::CharDevice(device_info)
        } else {
            FileType::BlockDevice(device_info)
        };
        view.create_file_with_mode(&path, file_type, mode & !abi.umask & 0o7777)
            .map_err(|error| errno::from_fs_error(&error))?;
        Ok(0)
    })()
    .unwrap_or_else(errno::to_result)
}

pub fn sys_mkdirat(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return errno::to_result(errno::EIO),
    };
    trapframe.increment_pc_next(&task);
    let dirfd = trapframe.get_arg(0) as i32;
    let mode = (trapframe.get_arg(2) as u32 & !abi.umask) & 0o7777;
    let path = match parse_c_string_from_userspace(&task, trapframe.get_arg(1), MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    let vfs = match task.vfs.read().clone() {
        Some(v) => v,
        None => return errno::to_result(errno::EIO),
    };
    let abs_path = match path_at_to_absolute(abi, &task, &vfs, dirfd, &path) {
        Ok(path) => path,
        Err(error) => return errno::to_result(error),
    };
    match vfs.create_file_with_mode(&abs_path, FileType::Directory, mode) {
        Ok(()) => 0,
        // Linux reports an existing final component, "/" included, as
        // EEXIST before anything else; `mkdir -p` relies on it.
        Err(_) if vfs.metadata(&abs_path).is_ok() => errno::to_result(errno::EEXIST),
        Err(error) => errno::to_result(errno::from_fs_error(&error)),
    }
}

fn write_linux_statfs(
    task: &crate::task::Task,
    userspace_address: usize,
    statistics: &LinuxStatFs,
) -> Result<(), usize> {
    if userspace_address == 0 {
        return Err(errno::EFAULT);
    }
    // SAFETY: `LinuxStatFs` is a fully initialized `repr(C)` plain-data value;
    // the resulting bytes are copied out before `statistics` can be dropped.
    let bytes = unsafe {
        core::slice::from_raw_parts(
            statistics as *const LinuxStatFs as *const u8,
            core::mem::size_of::<LinuxStatFs>(),
        )
    };
    if copy_to_user_pagewise(userspace_address, bytes, &task) == bytes.len() {
        Ok(())
    } else {
        Err(errno::EFAULT)
    }
}

fn linux_statfs_for_entry(
    abi: &LinuxAbi,
    entry: &crate::fs::vfs_v2::core::VfsEntry,
) -> LinuxStatFs {
    let node = entry.node();
    let filesystem = node
        .filesystem()
        .and_then(|filesystem| filesystem.upgrade());
    let mut result = LinuxStatFs::for_filesystem(filesystem.as_deref());
    if let Some(kind) = filesystem
        .as_deref()
        .and_then(|fs| abi.extensions.filesystem_type(fs))
    {
        result.f_type = kind;
    }
    result
}

/// Linux `statfs` implementation for Scarlet VFS paths.
///
/// # Arguments
///
/// * `trapframe.arg0` - Pointer to the pathname.
/// * `trapframe.arg1` - Pointer to a 64-bit asm-generic `statfs` structure.
///
/// # Returns
///
/// Zero on success or a negative Linux errno encoded as `usize`.
pub fn sys_statfs(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EIO),
    };
    let path_address = trapframe.get_arg(0);
    let output_address = trapframe.get_arg(1);
    trapframe.increment_pc_next(&task);

    let path = match parse_c_string_from_userspace(&task, path_address, MAX_PATH_LENGTH) {
        Ok(path) if !path.is_empty() => remap_shm_path(&path),
        Ok(_) => return errno::to_result(errno::ENOENT),
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    let vfs = match task.vfs.read().clone() {
        Some(vfs) => vfs,
        None => return errno::to_result(errno::EIO),
    };
    let (entry, _) = match vfs.resolve_path(&path) {
        Ok(resolved) => resolved,
        Err(error) => return errno::to_result(errno::from_fs_error(&error)),
    };
    let statistics = linux_statfs_for_entry(abi, entry.as_ref());
    match write_linux_statfs(&task, output_address, &statistics) {
        Ok(()) => 0,
        Err(error) => errno::to_result(error),
    }
}

/// Linux `fstatfs` implementation for an open file descriptor.
///
/// # Arguments
///
/// * `abi` - Linux descriptor table used to resolve the file descriptor.
/// * `trapframe.arg0` - File descriptor.
/// * `trapframe.arg1` - Pointer to a 64-bit asm-generic `statfs` structure.
///
/// # Returns
///
/// Zero on success or a negative Linux errno encoded as `usize`.
pub fn sys_fstatfs(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EIO),
    };
    let fd = trapframe.get_arg(0) as i32;
    let output_address = trapframe.get_arg(1);
    trapframe.increment_pc_next(&task);

    if fd < 0 {
        return errno::to_result(errno::EBADF);
    }
    let handle = match abi.get_handle(fd as usize) {
        Some(handle) => handle,
        None => return errno::to_result(errno::EBADF),
    };
    let object = match task.handle_table.get(handle) {
        Some(object) => object,
        None => return errno::to_result(errno::EBADF),
    };

    let statistics = object
        .as_file()
        .and_then(|file| {
            file.as_any()
                .downcast_ref::<crate::fs::vfs_v2::core::VfsFileObject>()
        })
        .map(|file| linux_statfs_for_entry(abi, file.get_vfs_entry().as_ref()))
        .unwrap_or_else(|| LinuxStatFs::for_filesystem(None));
    match write_linux_statfs(&task, output_address, &statistics) {
        Ok(()) => 0,
        Err(error) => errno::to_result(error),
    }
}

/// Linux sys_newfstat implementation for Scarlet VFS v2
///
/// Gets file status information from a file descriptor.
/// This is equivalent to stat() but uses a file descriptor instead of a path.
///
/// Arguments:
/// - abi: LinuxAbi context
/// - trapframe: Trapframe containing syscall arguments
///   - arg0: fd (file descriptor)
///   - arg1: stat_ptr (pointer to LinuxStat structure)
///
/// Returns:
/// - 0 on success
/// - usize::MAX (Linux -1) on error
pub fn sys_newfstat(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EIO),
    };
    let fd = trapframe.get_arg(0) as i32 as usize;
    let stat_ptr = trapframe.get_arg(1);
    trapframe.increment_pc_next(&task);

    let (stat, _) = match stat_from_fd(abi, &task, fd) {
        Ok(stat) => stat,
        Err(error) => return errno::to_result(error),
    };
    write_linux_stat(&task, stat_ptr, &stat)
        .map(|_| 0)
        .unwrap_or_else(errno::to_result)
}

/// Linux sys_unlinkat implementation for Scarlet VFS v2
///
/// Removes a file or directory relative to a directory file descriptor.
/// If dirfd == AT_FDCWD, uses the current working directory as the base.
/// Otherwise, resolves the base directory from the file descriptor.
///
/// Arguments:
/// - abi: LinuxAbi context
/// - trapframe: Trapframe containing syscall arguments
///   - arg0: dirfd (directory file descriptor)
///   - arg1: path_ptr (pointer to path string)
///   - arg2: flags (unlink flags)
///
/// Returns:
/// - 0 on success
/// - usize::MAX (Linux -1) on error
pub fn sys_unlinkat(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return usize::MAX,
    };

    let dirfd = trapframe.get_arg(0) as i32;
    let flags = trapframe.get_arg(2) as i32;

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);
    if flags & !0x200 != 0 {
        return errno::to_result(errno::EINVAL);
    }

    // Copy the path page by page: it can cross into a page the task has
    // not touched yet, or one not contiguous with the first.
    let path_str = match parse_c_string_from_userspace(&task, trapframe.get_arg(1), MAX_PATH_LENGTH)
    {
        Ok(path) => path,
        Err(crate::library::std::string::StringConversionError::ExceedsMaxLength) => {
            return errno::to_result(errno::ENAMETOOLONG);
        }
        Err(_) => return errno::to_result(errno::EFAULT),
    };

    let path_str = remap_shm_path(&path_str);
    if is_wl_shm_path(&path_str) {
        crate::println!("sys_unlinkat: shm ignore path='{}'", path_str);
        return 0;
    }

    // Linux constants for unlinkat
    const AT_FDCWD: i32 = -100;
    const AT_REMOVEDIR: i32 = 0x200;

    let vfs = match task.vfs.read().clone() {
        Some(v) => v,
        None => return errno::to_result(errno::EIO),
    };

    // Determine base directory for path resolution
    use crate::fs::vfs_v2::core::VfsFileObject;

    let (base_entry, base_mount) = if dirfd == AT_FDCWD {
        // Use current working directory as base
        vfs.get_cwd().unwrap_or_else(|| {
            let root_mount = vfs.mount_tree.root_mount.read().clone();
            (root_mount.root.clone(), root_mount)
        })
    } else {
        // Use directory file descriptor as base
        let handle = match abi.get_handle(dirfd as usize) {
            Some(h) => h,
            None => return errno::to_result(errno::EBADF),
        };
        let kernel_obj = match task.handle_table.get(handle) {
            Some(obj) => obj,
            None => return errno::to_result(errno::EBADF),
        };
        let file_obj = match kernel_obj.as_file() {
            Some(f) => f,
            None => return errno::to_result(errno::ENOTDIR),
        };
        let vfs_file_obj = match file_obj.as_any().downcast_ref::<VfsFileObject>() {
            Some(vfs_obj) => vfs_obj,
            None => return errno::to_result(errno::ENOTDIR),
        };
        (
            vfs_file_obj.get_vfs_entry().clone(),
            vfs_file_obj.get_mount_point().clone(),
        )
    };

    // Resolve the target path and perform the removal operation
    match vfs.resolve_path_from_with_options(
        &base_entry,
        &base_mount,
        &path_str,
        &crate::fs::vfs_v2::PathResolutionOptions::no_follow(),
    ) {
        Ok((entry, _mount_point)) => {
            let absolute_path = match path_at_to_absolute(abi, &task, &vfs, dirfd, &path_str) {
                Ok(path) => path,
                Err(error) => return errno::to_result(error),
            };

            // Get mutable reference to VFS for removal operations
            let vfs_mut = match task.vfs.write().clone() {
                Some(v) => v,
                None => return errno::to_result(errno::EIO),
            };

            // Check if AT_REMOVEDIR flag is set
            if flags & AT_REMOVEDIR != 0 {
                // Remove directory - check if it's actually a directory
                let node = entry.node();
                match node.metadata() {
                    Ok(metadata) => {
                        if metadata.file_type == FileType::Directory {
                            // Try to remove the directory using VFS remove operation
                            match vfs_mut.remove(&absolute_path) {
                                Ok(_) => 0,
                                Err(error) => errno::to_result(errno::from_fs_error(&error)),
                            }
                        } else {
                            errno::to_result(errno::ENOTDIR)
                        }
                    }
                    Err(error) => errno::to_result(errno::from_fs_error(&error)),
                }
            } else {
                // Without AT_REMOVEDIR, unlink removes anything but a
                // directory: one is EISDIR, which callers such as Go's
                // os.RemoveAll take as the cue to empty it first.
                match entry.node().metadata() {
                    Ok(metadata) if metadata.file_type == FileType::Directory => {
                        errno::to_result(errno::EISDIR)
                    }
                    Ok(_) => match vfs_mut.remove(&absolute_path) {
                        Ok(_) => 0,
                        Err(error) => errno::to_result(errno::from_fs_error(&error)),
                    },
                    Err(error) => errno::to_result(errno::from_fs_error(&error)),
                }
            }
        }
        Err(error) => errno::to_result(errno::from_fs_error(&error)),
    }
}

pub fn sys_epoll_create1(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return usize::MAX,
    };

    const EPOLL_CLOEXEC: i32 = 0o2000000;
    let flags = trapframe.get_arg(0) as i32;
    if flags & !EPOLL_CLOEXEC != 0 {
        trapframe.increment_pc_next(&task);
        return errno::to_result(errno::EINVAL);
    }

    trapframe.increment_pc_next(&task);

    let id = NEXT_EPOLL_HANDLE_ID.fetch_add(1, Ordering::Relaxed);
    let handle = EPOLL_HANDLE_BASE | (id & 0x0fff_ffff);
    crate::breadcrumb::drop(
        crate::breadcrumb::EPOLL_ALLOC_BEGIN,
        task.get_id() as u64,
        handle as u64,
    );
    let result = abi.allocate_fd(handle);
    crate::breadcrumb::drop(
        crate::breadcrumb::EPOLL_ALLOC_DONE,
        task.get_id() as u64,
        handle as u64,
    );
    match result {
        Ok(fd) => {
            if flags & EPOLL_CLOEXEC != 0 {
                let _ = abi.set_fd_flags(fd, FD_CLOEXEC);
            }
            fd
        }
        Err(_) => errno::to_result(errno::EMFILE),
    }
}

pub fn sys_epoll_ctl(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return errno::to_result(errno::EIO),
    };

    let epfd = trapframe.get_arg(0) as usize;
    let op = trapframe.get_arg(1) as i32;
    let fd = trapframe.get_arg(2) as i32;
    let event_ptr = trapframe.get_arg(3);

    trapframe.increment_pc_next(&task);

    let Some(epoll_handle) = abi.get_handle(epfd) else {
        return errno::to_result(errno::EBADF);
    };
    if !is_epoll_handle(epoll_handle) || fd < 0 {
        return errno::to_result(errno::EINVAL);
    }

    match op {
        EPOLL_CTL_ADD | EPOLL_CTL_MOD => {
            let Some((mut events, data)) = read_linux_epoll_event(&task, event_ptr) else {
                return errno::to_result(errno::EFAULT);
            };
            let Some(watched_handle) = abi.get_handle(fd as usize) else {
                return errno::to_result(errno::EBADF);
            };

            if watched_handle == epoll_handle {
                return errno::to_result(errno::EINVAL);
            }

            let Some(owner) = abi.fd_table.read().epolls.get(&epoll_handle).cloned() else {
                return errno::to_result(errno::EBADF);
            };
            let child_owner = if is_epoll_handle(watched_handle) {
                let Some(child) = abi.fd_table.read().epolls.get(&watched_handle).cloned() else {
                    return errno::to_result(errno::EBADF);
                };
                Some(child)
            } else {
                None
            };
            let mut subscriptions = if child_owner.is_some() {
                Some(Vec::new())
            } else {
                let Some(object) = task.handle_table.get(watched_handle) else {
                    return errno::to_result(errno::EBADF);
                };
                if let Some(file) = object.as_file()
                    && file.as_any().is::<crate::fs::vfs_v2::VfsFileObject>()
                    && file.metadata().is_ok_and(|metadata| {
                        matches!(
                            metadata.file_type,
                            FileType::RegularFile | FileType::Directory
                        )
                    })
                {
                    return errno::to_result(errno::EPERM);
                }
                let Some(selectable) = object.as_selectable() else {
                    return errno::to_result(errno::EPERM);
                };
                selectable.subscribe_readiness(
                    crate::object::capability::selectable::ReadyInterest {
                        read: events & EPOLLIN != 0,
                        write: events & EPOLLOUT != 0,
                        except: events & EPOLLPRI != 0,
                    },
                    &owner.waker,
                )
            };
            // Edge-triggered delivery needs producer notifications, including
            // transitions that happen between two readiness scans.
            if events & EPOLLET != 0 && subscriptions.is_none() {
                return errno::to_result(errno::EOPNOTSUPP);
            }

            // Linux ignores EPOLLWAKEUP when the caller lacks the authority.
            if !task
                .credentials
                .read()
                .permits(crate::shield::identity::INHIBIT_SUSPEND)
            {
                events &= !EPOLLWAKEUP;
            }
            let inhibitor = if events & EPOLLWAKEUP != 0 {
                match crate::system_power::wake::Inhibitor::new() {
                    Ok(token) => Some(alloc::sync::Arc::new(token)),
                    Err(_) => return errno::to_result(errno::ENOMEM),
                }
            } else {
                None
            };

            let watched_object = watched_identity(&task, watched_handle);
            let mut interests = epoll_interests().write();
            // A registration left by a closed descriptor whose number and
            // handle came back for this object ended with that close.
            interests.retain(|interest| {
                let stale = interest.epoll_handle == epoll_handle
                    && interest.fd == fd
                    && interest.watched_handle == watched_handle
                    && (interest.watched_object != watched_object || interest.is_stale(&task));
                if stale {
                    interest.delivery.lock().active = false;
                }
                !stale
            });
            if op == EPOLL_CTL_ADD && is_epoll_handle(watched_handle) {
                let mut pending = vec![watched_handle];
                let mut visited = Vec::new();
                while let Some(handle) = pending.pop() {
                    if handle == epoll_handle {
                        return errno::to_result(errno::ELOOP);
                    }
                    if visited.contains(&handle) {
                        continue;
                    }
                    visited.push(handle);
                    for child in interests
                        .iter()
                        .filter(|child| child.epoll_handle == handle)
                    {
                        if is_epoll_handle(child.watched_handle) {
                            pending.push(child.watched_handle);
                        }
                    }
                }
            }
            if let Some(child) = child_owner {
                subscriptions = Some(vec![child.waker.subscribe_readiness(&owner.waker)]);
            }
            if let Some(existing) = interests.iter_mut().find(|interest| {
                interest.epoll_handle == epoll_handle
                    && interest.fd == fd
                    && interest.watched_handle == watched_handle
            }) {
                if op == EPOLL_CTL_ADD {
                    return errno::to_result(errno::EEXIST);
                }
                existing.events = events;
                existing.data = data;
                existing.watched_handle = watched_handle;
                existing.inhibitor = inhibitor;
                existing.delivery.lock().active = false;
                existing.delivery =
                    alloc::sync::Arc::new(crate::sync::IrqSpinLock::new(EpollDelivery::new()));
                existing.subscriptions = subscriptions;
            } else {
                if op == EPOLL_CTL_MOD {
                    return errno::to_result(errno::ENOENT);
                }
                interests.push(EpollInterest {
                    epoll_handle,
                    fd,
                    watched_handle,
                    watched_object,
                    events,
                    data,
                    inhibitor,
                    subscriptions,
                    delivery: alloc::sync::Arc::new(crate::sync::IrqSpinLock::new(
                        EpollDelivery::new(),
                    )),
                });
            }
            drop(interests);
            owner.waker.wake_all();
            0
        }
        EPOLL_CTL_DEL => {
            let Some(watched_handle) = abi.get_handle(fd as usize) else {
                return errno::to_result(errno::EBADF);
            };
            let mut interests = epoll_interests().write();
            let before = interests.len();
            interests.retain(|interest| {
                let remove = interest.epoll_handle == epoll_handle
                    && interest.fd == fd
                    && interest.watched_handle == watched_handle;
                if remove {
                    interest.delivery.lock().active = false;
                }
                !remove
            });
            let removed = interests.len() != before;
            drop(interests);
            if !removed {
                errno::to_result(errno::ENOENT)
            } else {
                if let Some(owner) = abi.fd_table.read().epolls.get(&epoll_handle).cloned() {
                    owner.waker.wake_all();
                }
                0
            }
        }
        _ => errno::to_result(errno::EINVAL),
    }
}

// Interruptible Wakers stop sleeping when process control is queued. The
// syscall must then return so user-return dispatch can actually deliver it;
// re-entering the readiness loop would spin forever with that event pending.
fn linux_poll_interrupted(abi: &LinuxAbi, task: &crate::task::Task) -> bool {
    task.has_pending_process_control() || abi.has_pending_signals()
}

fn linux_poll_sleep(
    task: &crate::task::Task,
    trapframe: &mut Trapframe,
    timeout_ns: Option<u64>,
) -> Result<(), usize> {
    // Native Task::sleep_with_precision deliberately retries early wakes to
    // fulfil its full-duration contract. Linux poll/select must be interruptible,
    // especially with no FDs and no deadline (pause-like callers).
    let waker = crate::sync::Waker::new_interruptible("linux_poll_timeout");
    match waker.wait_with_timeout_precision_result(
        task.get_id(),
        trapframe,
        timeout_ns,
        crate::timer::TimerPrecision::Exact,
    ) {
        crate::sync::waker::WaitResult::Interrupted => Err(errno::EINTR),
        _ => Ok(()),
    }
}

pub fn sys_epoll_wait(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return errno::to_result(errno::EIO),
    };
    epoll_wait_for_task(abi, trapframe, &task)
}

fn epoll_wait_for_task(
    abi: &mut LinuxAbi,
    trapframe: &mut Trapframe,
    task: &crate::task::Task,
) -> usize {
    let epfd = trapframe.get_arg(0) as usize;
    let events_ptr = trapframe.get_arg(1);
    let maxevents = trapframe.get_arg(2) as usize;
    let timeout_ms = trapframe.get_arg(3) as i32;

    trapframe.increment_pc_next(&task);

    let Some(epoll_handle) = abi.get_handle(epfd) else {
        return errno::to_result(errno::EBADF);
    };
    if !is_epoll_handle(epoll_handle) || events_ptr == 0 || maxevents == 0 {
        return errno::to_result(errno::EINVAL);
    }
    let Some(owner) = abi.fd_table.read().epolls.get(&epoll_handle).cloned() else {
        return errno::to_result(errno::EBADF);
    };

    let timeout_ns = if timeout_ms < 0 {
        None
    } else {
        Some((timeout_ms as u64).saturating_mul(1_000_000))
    };
    let deadline =
        timeout_ns.map(|duration_ns| crate::timer::get_time_ns().saturating_add(duration_ns));

    loop {
        let interests: Vec<EpollInterest> = epoll_interests()
            .read()
            .iter()
            .filter(|interest| interest.epoll_handle == epoll_handle)
            .cloned()
            .collect();

        let mut ready_count = 0usize;
        let needs_recheck = interests.iter().any(|interest| {
            let state = interest.delivery.lock();
            state.active && state.armed && interest.subscriptions.is_none()
        });
        let mut delivered = Vec::new();
        for interest in &interests {
            if ready_count >= maxevents {
                break;
            }
            // Snapshot notifications before sampling the level: a producer
            // racing the scan then remains visible on the next iteration.
            let generations = interest.generations();
            let raw_ready = epoll_ready_events(abi, &task, interest);
            if interest
                .delivery
                .lock()
                .pending(interest.events, raw_ready, &generations)
                == 0
            {
                continue;
            }

            // Resolve lazy output pages before taking the delivery spinlock.
            // Another waiter may consume the event during that work.
            let mapping = task.vm_manager.mapping_transaction();
            let output = epoll_event_output(&mapping, events_ptr, ready_count);
            let generations = interest.generations();
            let raw_ready = epoll_ready_events(abi, &task, interest);
            let mut state = interest.delivery.lock();
            let ready = state.pending(interest.events, raw_ready, &generations);
            if ready == 0 {
                continue;
            }
            let Some(output) = output else {
                return errno::to_result(errno::EFAULT);
            };
            // SAFETY: the transaction keeps both writable aliases alive.
            unsafe { write_linux_epoll_event(output, ready, interest.data) };
            state.delivered(interest.events, ready, generations);
            drop(state);
            drop(mapping);
            acknowledge_linux_ready(task, interest.watched_handle, ready);
            delivered.push(interest.delivery.clone());
            ready_count += 1;
        }
        if ready_count != 0 {
            // Round-robin the ready set when userspace has a smaller output
            // array than the number of continuously ready descriptors.
            let mut registry = epoll_interests().write();
            for state in delivered {
                if let Some(index) = registry
                    .iter()
                    .position(|interest| alloc::sync::Arc::ptr_eq(&interest.delivery, &state))
                {
                    let interest = registry.remove(index);
                    registry.push(interest);
                }
            }
            return ready_count;
        }

        if matches!(timeout_ns, Some(0)) {
            return 0;
        }
        if let Some(deadline) = deadline
            && crate::timer::get_time_ns() >= deadline
        {
            return 0;
        }
        if linux_poll_interrupted(abi, task) {
            return errno::to_result(errno::EINTR);
        }
        let now = crate::timer::get_time_ns();
        let wait_ns = if needs_recheck {
            crate::object::capability::selectable::multi_readiness_recheck_delay(deadline, now)
        } else {
            deadline.map(|end| end.saturating_sub(now))
        };
        // Sources retain registrations for the whole epoll lifetime. Waker's
        // pre-wait latch closes the scan-to-sleep race, including ctl changes.
        if matches!(
            owner.waker.wait_with_timeout_precision_result(
                task.get_id(),
                trapframe,
                wait_ns,
                crate::timer::TimerPrecision::Exact,
            ),
            crate::sync::waker::WaitResult::Interrupted
        ) {
            return errno::to_result(errno::EINTR);
        }
    }
}

/// Linux epoll_pwait shares epoll_wait's readiness and interruption handling.
/// Temporary signal masks are not yet implemented.
///
/// Arguments:
/// - abi: LinuxAbi context
/// - trapframe: Trapframe containing syscall arguments
///   - arg0: epfd (epoll file descriptor)  
///   - arg1: events (pointer to epoll_event array)
///   - arg2: maxevents (maximum number of events)
///   - arg3: timeout (timeout in milliseconds)
///   - arg4: sigmask (signal mask)
///
/// Returns:
/// - number of ready events
/// - usize::MAX (Linux -1) on error
pub fn sys_epoll_pwait(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let _sigmask_ptr = trapframe.get_arg(4);

    sys_epoll_wait(abi, trapframe)
}

/// Minimal Linux pselect6 implementation.
///
/// The implementation evaluates all requested descriptors and, when none are
/// ready, waits on the first selectable descriptor before rechecking the full
/// set. Multi-object Waker registration is not available yet.
///
/// Arguments (register usage):
///   arg0: nfds (number of file descriptors to check)
///   arg1: readfds pointer (fd_set*)
///   arg2: writefds pointer (fd_set*)
///   arg3: exceptfds pointer (fd_set*)
///   arg4: timeout pointer (timespec*) or NULL
///   arg5: sigmask pointer (ignored)
///
/// Returns: number of ready descriptors, or -1 (usize::MAX) on error.
pub fn sys_pselect6(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return usize::MAX,
    };
    pselect6_for_task(abi, trapframe, &task)
}

fn pselect6_for_task(
    abi: &mut LinuxAbi,
    trapframe: &mut Trapframe,
    task: &crate::task::Task,
) -> usize {
    use crate::object::capability::selectable::{ReadyInterest, ReadySet, SelectWaitOutcome};

    trapframe.increment_pc_next(task);

    let nfds = trapframe.get_arg(0) as usize;
    let readfds_ptr = trapframe.get_arg(1);
    let writefds_ptr = trapframe.get_arg(2);
    let exceptfds_ptr = trapframe.get_arg(3);
    let timeout_ptr = trapframe.get_arg(4);
    let _sigmask_ptr = trapframe.get_arg(5);

    // Only support up to 64 fds in this minimal implementation.
    let max_fds = core::cmp::min(nfds, 64);

    // Translate fd_set user pointers (treat as u64 bitmask)
    let mut in_read: u64 = 0;
    let mut in_write: u64 = 0;
    let mut in_except: u64 = 0;
    if readfds_ptr != 0 {
        let mut bytes = [0u8; 8];
        if copy_from_user_pagewise(&mut bytes, readfds_ptr, &task) != bytes.len() {
            return errno::to_result(errno::EFAULT);
        }
        in_read = u64::from_ne_bytes(bytes);
    }
    if writefds_ptr != 0 {
        let mut bytes = [0u8; 8];
        if copy_from_user_pagewise(&mut bytes, writefds_ptr, &task) != bytes.len() {
            return errno::to_result(errno::EFAULT);
        }
        in_write = u64::from_ne_bytes(bytes);
    }
    if exceptfds_ptr != 0 {
        let mut bytes = [0u8; 8];
        if copy_from_user_pagewise(&mut bytes, exceptfds_ptr, &task) != bytes.len() {
            return errno::to_result(errno::EFAULT);
        }
        in_except = u64::from_ne_bytes(bytes);
    }

    let mut timeout_ns: Option<u64> = None;
    if timeout_ptr != 0 {
        timeout_ns = match read_linux_timespec_timeout_ns(&task, timeout_ptr) {
            Ok(timeout_ns) => Some(timeout_ns),
            Err(error) => return errno::to_result(error),
        };
    }

    // First pass: compute immediate readiness; default-ready for non-selectables
    let mut out_read: u64 = 0;
    let mut out_write: u64 = 0;
    let mut out_except: u64 = 0;
    let mut any_ready = false;
    let mut first_selectable_fd: Option<usize> = None;
    let mut selectable_count = 0usize;

    for fd in 0..max_fds {
        let bit = 1u64 << fd;
        let want_read = (in_read & bit) != 0;
        let want_write = (in_write & bit) != 0;
        let want_except = (in_except & bit) != 0;
        if !(want_read || want_write || want_except) {
            continue;
        }

        // Resolve handle → KernelObject
        let Some(handle) = abi.get_handle(fd) else {
            return errno::to_result(errno::EBADF);
        };
        let Some(kobj) = task.handle_table.get(handle) else {
            return errno::to_result(errno::EBADF);
        };

        // Use generic Selectable if available; otherwise default policy
        if let Some(sel) = kobj.as_selectable() {
            // Remember first selectable for potential blocking
            if first_selectable_fd.is_none() {
                first_selectable_fd = Some(fd);
            }
            selectable_count += 1;

            let interest = ReadyInterest {
                read: want_read,
                write: want_write,
                except: want_except,
            };
            let rs: ReadySet = sel.current_ready(interest);
            if rs.read {
                out_read |= bit;
                any_ready = true;
            }
            if rs.write {
                out_write |= bit;
                any_ready = true;
            }
            if rs.except {
                out_except |= bit;
                any_ready = true;
            }
        } else {
            // Default: treat as immediately ready (non-selectable path)
            if want_read {
                out_read |= bit;
                any_ready = true;
            }
            if want_write {
                out_write |= bit;
                any_ready = true;
            }
            // except always false in this minimal implementation
        }
    }

    fn reevaluate_pselect_fds(
        abi: &LinuxAbi,
        task: &crate::task::Task,
        max_fds: usize,
        in_read: u64,
        in_write: u64,
        in_except: u64,
    ) -> (u64, u64, u64, bool) {
        let mut out_read = 0u64;
        let mut out_write = 0u64;
        let mut out_except = 0u64;

        for fd in 0..max_fds {
            let bit = 1u64 << fd;
            let want_read = (in_read & bit) != 0;
            let want_write = (in_write & bit) != 0;
            let want_except = (in_except & bit) != 0;
            if !(want_read || want_write || want_except) {
                continue;
            }
            let Some(handle) = abi.get_handle(fd) else {
                continue;
            };
            let Some(kobj) = task.handle_table.get(handle) else {
                continue;
            };

            if let Some(sel) = kobj.as_selectable() {
                let ready = sel.current_ready(ReadyInterest {
                    read: want_read,
                    write: want_write,
                    except: want_except,
                });
                if ready.read {
                    out_read |= bit;
                }
                if ready.write {
                    out_write |= bit;
                }
                if ready.except {
                    out_except |= bit;
                }
            } else {
                if want_read {
                    out_read |= bit;
                }
                if want_write {
                    out_write |= bit;
                }
            }
        }

        let any_ready = (out_read | out_write | out_except) != 0;
        (out_read, out_write, out_except, any_ready)
    }

    // If nothing is ready and a non-zero timeout is provided, wait then
    // re-evaluate every requested descriptor. A single selectable can use its
    // Waker directly; multiple selectables anchor a timed wait to the first
    // descriptor and periodically recheck the rest.
    if !any_ready {
        let zero_poll = matches!(timeout_ns, Some(t) if t == 0);
        if !zero_poll {
            if linux_poll_interrupted(abi, task) {
                return errno::to_result(errno::EINTR);
            }
            if selectable_count > 1 {
                use crate::object::capability::selectable::multi_readiness_recheck_delay;
                use crate::timer::get_time_ns;

                let deadline =
                    timeout_ns.map(|duration_ns| get_time_ns().saturating_add(duration_ns));
                loop {
                    if linux_poll_interrupted(abi, task) {
                        return errno::to_result(errno::EINTR);
                    }
                    let Some(recheck_delay_ns) =
                        multi_readiness_recheck_delay(deadline, get_time_ns())
                    else {
                        break;
                    };

                    let fd_wait = first_selectable_fd
                        .expect("multiple selectable descriptors must have a first descriptor");
                    let bit = 1u64 << fd_wait;
                    let mut anchored = false;
                    if let Some(handle) = abi.get_handle(fd_wait)
                        && let Some(kobj) = task.handle_table.get(handle)
                        && let Some(sel) = kobj.as_selectable()
                    {
                        let outcome = sel.wait_until_ready(
                            ReadyInterest {
                                read: (in_read & bit) != 0,
                                write: (in_write & bit) != 0,
                                except: (in_except & bit) != 0,
                            },
                            trapframe,
                            Some(recheck_delay_ns),
                            0,
                        );
                        if outcome == SelectWaitOutcome::Interrupted {
                            return errno::to_result(errno::EINTR);
                        }
                        anchored = true;
                    }
                    if !anchored {
                        if let Err(error) =
                            linux_poll_sleep(task, trapframe, Some(recheck_delay_ns))
                        {
                            return errno::to_result(error);
                        }
                    }

                    (out_read, out_write, out_except, any_ready) =
                        reevaluate_pselect_fds(abi, &task, max_fds, in_read, in_write, in_except);
                    if any_ready {
                        break;
                    }
                }
            } else if let Some(fd_wait) = first_selectable_fd {
                use crate::timer::get_time_ns;

                let bit = 1u64 << fd_wait;
                let want_read = (in_read & bit) != 0;
                let want_write = (in_write & bit) != 0;
                let want_except = (in_except & bit) != 0;
                let deadline =
                    timeout_ns.map(|duration_ns| get_time_ns().saturating_add(duration_ns));
                loop {
                    if linux_poll_interrupted(abi, task) {
                        return errno::to_result(errno::EINTR);
                    }
                    let remaining_ns =
                        deadline.map(|deadline| deadline.saturating_sub(get_time_ns()));
                    if matches!(remaining_ns, Some(0)) {
                        break;
                    }

                    if let Some(handle) = abi.get_handle(fd_wait)
                        && let Some(kobj) = task.handle_table.get(handle)
                        && let Some(sel) = kobj.as_selectable()
                    {
                        let outcome = sel.wait_until_ready(
                            ReadyInterest {
                                read: want_read,
                                write: want_write,
                                except: want_except,
                            },
                            trapframe,
                            remaining_ns,
                            0,
                        );
                        if outcome == SelectWaitOutcome::Interrupted {
                            return errno::to_result(errno::EINTR);
                        }
                    }

                    (out_read, out_write, out_except, any_ready) =
                        reevaluate_pselect_fds(abi, &task, max_fds, in_read, in_write, in_except);
                    if any_ready || deadline.is_some_and(|deadline| get_time_ns() >= deadline) {
                        break;
                    }
                }
            } else {
                if let Err(error) = linux_poll_sleep(task, trapframe, timeout_ns) {
                    return errno::to_result(error);
                }
            }
        }
    }

    if !any_ready && !matches!(timeout_ns, Some(0)) && linux_poll_interrupted(abi, task) {
        return errno::to_result(errno::EINTR);
    }

    // Write back fd_sets with results
    if readfds_ptr != 0 {
        if copy_to_user_pagewise(readfds_ptr, &out_read.to_ne_bytes(), &task) != 8 {
            return errno::to_result(errno::EFAULT);
        }
    }
    if writefds_ptr != 0 {
        if copy_to_user_pagewise(writefds_ptr, &out_write.to_ne_bytes(), &task) != 8 {
            return errno::to_result(errno::EFAULT);
        }
    }
    if exceptfds_ptr != 0 {
        if copy_to_user_pagewise(exceptfds_ptr, &out_except.to_ne_bytes(), &task) != 8 {
            return errno::to_result(errno::EFAULT);
        }
    }

    for fd in 0..max_fds {
        let bit = 1u64 << fd;
        let events = if out_read & bit != 0 { EPOLLIN } else { 0 }
            | if out_write & bit != 0 { EPOLLOUT } else { 0 }
            | if out_except & bit != 0 { EPOLLPRI } else { 0 };
        if let Some(handle) = abi.get_handle(fd) {
            acknowledge_linux_ready(task, handle, events);
        }
    }
    // Return count of ready fds
    let ready_count = out_read.count_ones() as usize
        + out_write.count_ones() as usize
        + out_except.count_ones() as usize;

    if MOZC_IPC_TRACE_ENABLED && is_mozc_server_task(&task) {
        crate::println!(
            "[linux mozc-ipc] pselect task_global={} task_local={} nfds={} read={:#x}->{:#x} write={:#x}->{:#x} except={:#x}->{:#x} timeout_ns={:?} ready={}",
            task.get_id(),
            task.try_get_namespace_id().unwrap_or(0),
            nfds,
            in_read,
            out_read,
            in_write,
            out_write,
            in_except,
            out_except,
            timeout_ns,
            ready_count
        );
    }

    ready_count
}

/// Minimal Linux ppoll implementation
///
/// Arguments
///   arg0: fds_ptr (struct pollfd*)
///   arg1: nfds (usize)
///   arg2: timeout_ptr (timespec*) or NULL
///   arg3: sigmask (ignored)
///   arg4: sigsetsize (ignored)
///
/// Returns: number of fds with non-zero revents, or -1 (usize::MAX) on error.
pub fn sys_ppoll(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return usize::MAX,
    };
    ppoll_for_task(abi, trapframe, &task)
}

fn ppoll_for_task(
    abi: &mut LinuxAbi,
    trapframe: &mut Trapframe,
    task: &crate::task::Task,
) -> usize {
    use crate::object::capability::selectable::{ReadyInterest, ReadySet, SelectWaitOutcome};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    const POLLIN: i16 = 0x0001;
    const POLLPRI: i16 = 0x0002;
    const POLLOUT: i16 = 0x0004;
    const POLLERR: i16 = 0x0008;
    const POLLHUP: i16 = 0x0010;
    const POLLNVAL: i16 = 0x0020;

    let fds_ptr = trapframe.get_arg(0);
    let nfds = trapframe.get_arg(1) as usize;
    let timeout_ptr = trapframe.get_arg(2);
    let _sigmask = trapframe.get_arg(3);
    let _sigsetsize = trapframe.get_arg(4);

    trapframe.increment_pc_next(&task);

    let mut timeout_ns: Option<u64> = None;
    if timeout_ptr != 0 {
        timeout_ns = match read_linux_timespec_timeout_ns(&task, timeout_ptr) {
            Ok(timeout_ns) => Some(timeout_ns),
            Err(error) => return errno::to_result(error),
        };
    }

    if nfds == 0 {
        if !matches!(timeout_ns, Some(0)) {
            if linux_poll_interrupted(abi, task) {
                return errno::to_result(errno::EINTR);
            }
            if let Err(error) = linux_poll_sleep(task, trapframe, timeout_ns) {
                return errno::to_result(error);
            }
            if linux_poll_interrupted(abi, task) {
                return errno::to_result(errno::EINTR);
            }
        }
        return 0;
    }

    if fds_ptr == 0 {
        return errno::to_result(errno::EFAULT);
    }
    if nfds > super::MAX_FDS {
        return errno::to_result(errno::EINVAL);
    }
    let mut fds = Vec::new();
    if fds.try_reserve_exact(nfds).is_err() {
        return errno::to_result(errno::ENOMEM);
    }
    for index in 0..nfds {
        let Some(ptr) = index
            .checked_mul(core::mem::size_of::<PollFd>())
            .and_then(|offset| fds_ptr.checked_add(offset))
        else {
            return errno::to_result(errno::EFAULT);
        };
        let mut bytes = [0u8; core::mem::size_of::<PollFd>()];
        if copy_from_user_pagewise(&mut bytes, ptr, &task) != bytes.len() {
            return errno::to_result(errno::EFAULT);
        }
        fds.push(PollFd {
            fd: i32::from_ne_bytes(bytes[..4].try_into().unwrap()),
            events: i16::from_ne_bytes(bytes[4..6].try_into().unwrap()),
            revents: 0,
        });
    }

    struct EvalResult {
        ready: bool,
        selectable: bool,
    }

    fn eval_pfd(pfd: &mut PollFd, abi_ref: &LinuxAbi, task_ref: &crate::task::Task) -> EvalResult {
        pfd.revents = 0;
        if pfd.fd < 0 {
            return EvalResult {
                // Linux poll ignores negative descriptors. Callers commonly
                // use -1 to disable an entry without compacting the array.
                ready: false,
                selectable: false,
            };
        }
        let fd_usize = pfd.fd as usize;
        let Some(handle) = abi_ref.get_handle(fd_usize) else {
            pfd.revents |= POLLNVAL;
            return EvalResult {
                ready: true,
                selectable: false,
            };
        };
        let Some(kobj) = task_ref.handle_table.get(handle) else {
            pfd.revents |= POLLNVAL;
            return EvalResult {
                ready: true,
                selectable: false,
            };
        };

        let want_read = (pfd.events & POLLIN) != 0;
        let want_write = (pfd.events & POLLOUT) != 0;
        let want_except = (pfd.events & POLLPRI) != 0;

        let mut selectable = false;

        if let Some(sel) = kobj.as_selectable() {
            if sel.is_hung_up() {
                pfd.revents |= POLLHUP;
            }
            selectable = want_read || want_write || want_except;
            let rs: ReadySet = sel.current_ready(ReadyInterest {
                read: want_read,
                write: want_write,
                except: want_except,
            });
            if rs.read && want_read {
                pfd.revents |= POLLIN;
            }
            if rs.write && want_write {
                pfd.revents |= POLLOUT;
            }
            if rs.except && want_except {
                pfd.revents |= POLLPRI;
            }
        } else {
            if want_read {
                pfd.revents |= POLLIN;
            }
            if want_write {
                pfd.revents |= POLLOUT;
            }
        }

        if let Some(pipe) = kobj.as_pipe() {
            if pipe.is_readable() && !pipe.has_writers() {
                pfd.revents |= POLLHUP;
                if want_read && (pfd.revents & POLLIN) == 0 {
                    pfd.revents |= POLLIN;
                }
            }
            if pipe.is_writable() && !pipe.has_readers() {
                pfd.revents |= POLLERR | POLLHUP;
            }
        }

        EvalResult {
            ready: pfd.revents != 0,
            selectable,
        }
    }

    let mut any_ready = false;
    let mut first_selectable_index: Option<usize> = None;
    let mut selectable_count = 0usize;
    {
        let abi_ref = &*abi;
        let task_ref: &crate::task::Task = &*task;
        for (idx, pfd) in fds.iter_mut().enumerate() {
            let eval = eval_pfd(pfd, abi_ref, task_ref);
            if eval.ready {
                any_ready = true;
            }
            if eval.selectable {
                selectable_count += 1;
            }
            if first_selectable_index.is_none() && eval.selectable {
                first_selectable_index = Some(idx);
            }
        }
    }

    if !any_ready {
        let zero_poll = matches!(timeout_ns, Some(t) if t == 0);
        if !zero_poll {
            if linux_poll_interrupted(abi, task) {
                return errno::to_result(errno::EINTR);
            }
            if selectable_count > 1 {
                use crate::object::capability::selectable::multi_readiness_recheck_delay;
                use crate::timer::get_time_ns;

                let deadline =
                    timeout_ns.map(|duration_ns| get_time_ns().saturating_add(duration_ns));
                loop {
                    if linux_poll_interrupted(abi, task) {
                        return errno::to_result(errno::EINTR);
                    }
                    let Some(recheck_delay_ns) =
                        multi_readiness_recheck_delay(deadline, get_time_ns())
                    else {
                        break;
                    };

                    // Register with one real readiness source and use the
                    // bounded timeout to rescan the rest. Sleeping only on a
                    // timer here can strand a multi-fd event loop even though
                    // its primary socket has become readable.
                    let wait_idx = first_selectable_index
                        .expect("multiple selectable descriptors must have a first descriptor");
                    let pfd = &fds[wait_idx];
                    let mut anchored = false;
                    if pfd.fd >= 0 {
                        let fd = pfd.fd as usize;
                        if let Some(handle) = abi.get_handle(fd)
                            && let Some(kobj) = task.handle_table.get(handle)
                            && let Some(sel) = kobj.as_selectable()
                        {
                            let outcome = sel.wait_until_ready(
                                ReadyInterest {
                                    read: (pfd.events & POLLIN) != 0,
                                    write: (pfd.events & POLLOUT) != 0,
                                    except: (pfd.events & POLLPRI) != 0,
                                },
                                trapframe,
                                Some(recheck_delay_ns),
                                0,
                            );
                            if outcome == SelectWaitOutcome::Interrupted {
                                return errno::to_result(errno::EINTR);
                            }
                            anchored = true;
                        }
                    }
                    if !anchored {
                        if let Err(error) =
                            linux_poll_sleep(task, trapframe, Some(recheck_delay_ns))
                        {
                            return errno::to_result(error);
                        }
                    }

                    any_ready = false;
                    {
                        let abi_ref = &*abi;
                        let task_ref: &crate::task::Task = &*task;
                        for pfd in fds.iter_mut() {
                            let eval = eval_pfd(pfd, abi_ref, task_ref);
                            if eval.ready {
                                any_ready = true;
                            }
                        }
                    }

                    if any_ready {
                        break;
                    }
                }
            } else if let Some(wait_idx) = first_selectable_index {
                use crate::timer::get_time_ns;

                let deadline =
                    timeout_ns.map(|duration_ns| get_time_ns().saturating_add(duration_ns));
                loop {
                    if linux_poll_interrupted(abi, task) {
                        return errno::to_result(errno::EINTR);
                    }
                    let remaining_timeout = if let Some(deadline) = deadline {
                        let now = get_time_ns();
                        if now >= deadline {
                            break;
                        }
                        Some(deadline.saturating_sub(now))
                    } else {
                        None
                    };

                    let mut wait_outcome = SelectWaitOutcome::Ready;
                    let pfd = &fds[wait_idx];
                    if pfd.fd >= 0 {
                        let fd_usize = pfd.fd as usize;
                        let abi_ref = &*abi;
                        let task_ref: &crate::task::Task = &*task;
                        if let Some(handle) = abi_ref.get_handle(fd_usize) {
                            if let Some(kobj) = task_ref.handle_table.get(handle) {
                                if let Some(sel) = kobj.as_selectable() {
                                    let want_read = (pfd.events & POLLIN) != 0;
                                    let want_write = (pfd.events & POLLOUT) != 0;
                                    let want_except = (pfd.events & POLLPRI) != 0;
                                    wait_outcome = sel.wait_until_ready(
                                        ReadyInterest {
                                            read: want_read,
                                            write: want_write,
                                            except: want_except,
                                        },
                                        trapframe,
                                        remaining_timeout,
                                        0,
                                    );
                                }
                            }
                        }
                    }

                    any_ready = false;
                    {
                        let abi_ref = &*abi;
                        let task_ref: &crate::task::Task = &*task;
                        for pfd in fds.iter_mut() {
                            let eval = eval_pfd(pfd, abi_ref, task_ref);
                            if eval.ready {
                                any_ready = true;
                            }
                        }
                    }

                    if !any_ready && wait_outcome == SelectWaitOutcome::Interrupted {
                        return errno::to_result(errno::EINTR);
                    }
                    if any_ready || wait_outcome == SelectWaitOutcome::TimedOut {
                        break;
                    }
                }
            } else {
                if let Err(error) = linux_poll_sleep(task, trapframe, timeout_ns) {
                    return errno::to_result(error);
                }
            }
        }
    }

    if !any_ready && !matches!(timeout_ns, Some(0)) && linux_poll_interrupted(abi, task) {
        return errno::to_result(errno::EINTR);
    }

    let mut count = 0usize;
    for (index, pfd) in fds.iter().enumerate() {
        if pfd.revents != 0 {
            count += 1;
        }
        let Some(ptr) = index
            .checked_mul(core::mem::size_of::<PollFd>())
            .and_then(|offset| fds_ptr.checked_add(offset + 6))
        else {
            return errno::to_result(errno::EFAULT);
        };
        if copy_to_user_pagewise(ptr, &pfd.revents.to_ne_bytes(), &task) != 2 {
            return errno::to_result(errno::EFAULT);
        }
    }
    for pfd in &fds {
        if pfd.fd >= 0
            && let Some(handle) = abi.get_handle(pfd.fd as usize)
        {
            acknowledge_linux_ready(task, handle, pfd.revents as u32);
        }
    }
    count
}

/// Change the retained inode mode through the VFS.
pub fn sys_fchmod(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return usize::MAX,
    };

    let fd = trapframe.get_arg(0) as i32;
    let mode = trapframe.get_arg(1) as u32;

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);

    // Validate the file descriptor
    let handle = match abi.get_data_handle(fd as usize) {
        Some(h) => h,
        None => return errno::to_result(errno::EBADF),
    };

    let Some(object) = task.handle_table.get(handle) else {
        return errno::to_result(errno::EBADF);
    };
    let Some(file) = object.as_file() else {
        return errno::to_result(errno::EBADF);
    };
    let Some(vfs_file) = file
        .as_any()
        .downcast_ref::<crate::fs::vfs_v2::core::VfsFileObject>()
    else {
        return errno::to_result(errno::EINVAL);
    };
    if !vfs_file.get_mount_point().restrictions.allows_writes() {
        return errno::to_result(errno::EROFS);
    }
    vfs_file
        .get_vfs_entry()
        .node()
        .set_mode(mode)
        .err()
        .map_or(0, |error| errno::to_result(errno::from_fs_error(&error)))
}

/// Change the mode of the resolved inode.
///
/// Arguments:
/// - abi: LinuxAbi context
/// - trapframe: Trapframe containing syscall arguments
///   - arg0: dirfd (directory file descriptor, or AT_FDCWD)
///   - arg1: pathname
///   - arg2: mode (new file permissions)
///   - arg3: flags
///
/// Returns:
/// - 0 on success
/// - usize::MAX (Linux -1) if the path pointer is invalid
pub fn sys_fchmodat(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return usize::MAX,
    };

    let dirfd = trapframe.get_arg(0) as i32;
    trapframe.increment_pc_next(&task);

    let mode = trapframe.get_arg(2) as u32;
    let path = match parse_c_string_from_userspace(&task, trapframe.get_arg(1), MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    let Some(vfs) = task.get_vfs() else {
        return errno::to_result(errno::EIO);
    };
    let absolute = match path_at_to_absolute(abi, &task, &vfs, dirfd, &path) {
        Ok(path) => path,
        Err(error) => return errno::to_result(error),
    };
    vfs.chmod(&absolute, mode)
        .err()
        .map_or(0, |error| errno::to_result(errno::from_fs_error(&error)))
}

/// Linux umask for subsequent file and directory creation.
///
/// Arguments:
/// - abi: LinuxAbi context
/// - trapframe: Trapframe containing syscall arguments
///   - arg0: mask (new file creation mask)
///
/// Returns:
/// - The provided mask value (simulating the previous umask)
pub fn sys_umask(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return usize::MAX,
    };

    let mask = trapframe.get_arg(0) as u32;

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);

    let previous = abi.umask;
    abi.umask = mask & 0o777;
    previous as usize
}

/// Linux sys_readlinkat implementation
///
/// Reads the target of a symbolic link relative to a directory file descriptor.
/// Properly queries the VFS and does not append a null terminator.
///
/// Arguments:
/// - abi: LinuxAbi context  
/// - trapframe: Trapframe containing syscall arguments
///   - arg0: dirfd (directory file descriptor or AT_FDCWD)
///   - arg1: pathname (pointer to path string)
///   - arg2: buf (buffer to store link contents)
///   - arg3: bufsiz (size of buffer)
///
/// Returns:
/// - Number of bytes placed in buf on success
/// - usize::MAX (Linux -1) on error
pub fn sys_readlinkat(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return errno::to_result(errno::EIO),
    };

    let dirfd = trapframe.get_arg(0) as i32;
    let pathname_ptr = trapframe.get_arg(1);
    let buf_ptr = trapframe.get_arg(2);
    let bufsiz = trapframe.get_arg(3) as usize;

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);

    // Linux takes the size as an `int` and rejects an empty buffer.
    if bufsiz as i32 <= 0 {
        return errno::to_result(errno::EINVAL);
    }

    // Parse the pathname
    let path_str = match parse_c_string_from_userspace(&task, pathname_ptr, MAX_PATH_LENGTH) {
        Ok(s) => s,
        Err(_) => return errno::to_result(errno::EFAULT),
    };

    if MOZC_IPC_TRACE_ENABLED && is_mozc_server_task(&task) {
        crate::println!(
            "[linux mozc-ipc] readlink task_global={} task_local={} path='{}' bufsiz={}",
            task.get_id(),
            task.try_get_namespace_id().unwrap_or(0),
            path_str,
            bufsiz
        );
    }

    // Scarlet does not mount a synthetic procfs yet, but Linux applications
    // rely on this symlink for executable identity checks. In particular,
    // Mozc's watchdog validates the peer returned by SO_PEERCRED before it
    // sends its periodic cleanup request. Resolve the namespace-visible task
    // directly and expose the immutable exec identity rather than its mutable
    // PR_SET_NAME task name.
    if let Some(selector) = proc_exe_selector(&path_str) {
        let identity = match resolve_proc_exe_identity(&task, &path_str, selector) {
            Ok(identity) => identity,
            Err(error) => return errno::to_result(error),
        };
        if MOZC_IPC_TRACE_ENABLED {
            crate::println!(
                "[linux proc-exe] path='{}' caller_global={} caller_local={} target_global={} leader={} -> '{}'",
                path_str,
                task.get_id(),
                task.try_get_namespace_id().unwrap_or(0),
                identity.target_id,
                identity.leader_id,
                identity.path
            );
        }
        let target_bytes = identity.path.as_bytes();
        let copy_len = core::cmp::min(target_bytes.len(), bufsiz);
        if copy_to_user_pagewise(buf_ptr, &target_bytes[..copy_len], &task) != copy_len {
            return errno::to_result(errno::EFAULT);
        }
        return copy_len;
    }

    if let Some(target) = super::mount_namespace::link(&task, &path_str) {
        let size = target.len().min(bufsiz);
        return if copy_to_user_pagewise(buf_ptr, &target.as_bytes()[..size], &task) == size {
            size
        } else {
            errno::to_result(errno::EFAULT)
        };
    }
    if let Some(target) = super::proc_fd::self_fd_link_target(abi, &task, &path_str) {
        let target = match target {
            Ok(target) => target,
            Err(error) => return errno::to_result(error),
        };
        let copy_len = target.len().min(bufsiz);
        if copy_to_user_pagewise(buf_ptr, &target.as_bytes()[..copy_len], &task) != copy_len {
            return errno::to_result(errno::EFAULT);
        }
        return copy_len;
    }

    // Acquire VFS
    let vfs = match task.vfs.read().clone() {
        Some(v) => v,
        None => return errno::to_result(errno::EIO),
    };

    // Determine base directory (entry and mount) for path resolution
    use crate::fs::vfs_v2::core::VfsFileObject;
    const AT_FDCWD: i32 = -100;

    let (base_entry, base_mount) = if dirfd == AT_FDCWD {
        vfs.get_cwd().unwrap_or_else(|| {
            let root_mount = vfs.mount_tree.root_mount.read().clone();
            (root_mount.root.clone(), root_mount)
        })
    } else {
        // Resolve base from dirfd
        let handle = match abi.get_handle(dirfd as usize) {
            Some(h) => h,
            None => return errno::to_result(errno::EBADF),
        };
        let kernel_obj = match task.handle_table.get(handle) {
            Some(obj) => obj,
            None => return errno::to_result(errno::EBADF),
        };
        let file_obj = match kernel_obj.as_file() {
            Some(f) => f,
            None => return errno::to_result(errno::ENOTDIR),
        };
        let vfs_file_obj = match file_obj.as_any().downcast_ref::<VfsFileObject>() {
            Some(vfs_obj) => vfs_obj,
            None => return errno::to_result(errno::ENOTDIR),
        };
        (
            vfs_file_obj.get_vfs_entry().clone(),
            vfs_file_obj.get_mount_point().clone(),
        )
    };

    // Resolve the path from the base (do not follow the final link)
    let (entry, _mp) = match vfs.resolve_path_from_with_options(
        &base_entry,
        &base_mount,
        &path_str,
        &crate::fs::vfs_v2::manager::PathResolutionOptions::no_follow(),
    ) {
        Ok(v) => v,
        Err(e) => return errno::to_result(errno::from_fs_error(&e)),
    };

    // Ensure the target is a symlink and obtain its target
    let node = entry.node();
    let metadata = match node.metadata() {
        Ok(m) => m,
        Err(e) => return errno::to_result(errno::from_fs_error(&e)),
    };

    let target = match metadata.file_type {
        FileType::SymbolicLink(ref t) => t.as_str(),
        _ => return errno::to_result(errno::EINVAL), // Not a symlink
    };

    // Copy to user buffer (no null terminator), truncated if needed
    let target_bytes = target.as_bytes();
    let copy_len = core::cmp::min(target_bytes.len(), bufsiz);

    if copy_to_user_pagewise(buf_ptr, &target_bytes[..copy_len], &task) != copy_len {
        return errno::to_result(errno::EFAULT);
    }

    copy_len
}

fn proc_exe_selector(path: &str) -> Option<&str> {
    let selector = path.strip_prefix("/proc/")?.strip_suffix("/exe")?;
    (!selector.is_empty() && !selector.contains('/')).then_some(selector)
}

struct ProcExeIdentity {
    target_id: usize,
    leader_id: usize,
    path: String,
}

fn proc_exe_stat(
    task: &crate::task::Task,
    source_path: &str,
    selector: &str,
    nofollow: bool,
) -> Result<(LinuxStat, u64), usize> {
    let identity = resolve_proc_exe_identity(task, source_path, selector)?;
    if nofollow {
        return Ok((
            proc_exe_linux_stat(identity.leader_id as u64, identity.path.len()),
            0,
        ));
    }
    // Resolve in the executable owner's view, not the caller's filesystem.
    // Task currently retains the executable path rather than an open inode;
    // deleted/replaced executables therefore retain that existing limitation.
    let owner = get_task_by_id(identity.leader_id).ok_or(errno::ENOENT)?;
    let vfs = owner.get_vfs().ok_or(errno::EIO)?;
    let (entry, _) = vfs
        .resolve_path(&identity.path)
        .map_err(|error| errno::from_fs_error(&error))?;
    let node = entry.node();
    let metadata = node
        .metadata()
        .map_err(|error| errno::from_fs_error(&error))?;
    let mut stat = LinuxStat::from_metadata(&metadata);
    apply_node_attributes(&mut stat, &metadata, node.as_ref())?;
    Ok((stat, metadata.created_time))
}

fn resolve_proc_exe_identity(
    task: &crate::task::Task,
    source_path: &str,
    selector: &str,
) -> Result<ProcExeIdentity, usize> {
    let target_id = match selector {
        "self" | "thread-self" => task.get_thread_group_id(),
        pid => pid
            .parse::<usize>()
            .ok()
            .and_then(|pid| task.get_namespace().resolve_global_id(pid))
            .ok_or_else(|| {
                if MOZC_IPC_TRACE_ENABLED {
                    crate::println!(
                        "[linux proc-exe] path='{}' caller_global={} caller_local={} selector='{}' unresolved",
                        source_path,
                        task.get_id(),
                        task.try_get_namespace_id().unwrap_or(0),
                        selector
                    );
                }
                errno::ENOENT
            })?,
    };
    let target = get_task_by_id(target_id).ok_or_else(|| {
        if MOZC_IPC_TRACE_ENABLED {
            crate::println!(
                "[linux proc-exe] path='{}' selector='{}' global={} missing",
                source_path,
                selector,
                target_id
            );
        }
        errno::ENOENT
    })?;
    let leader = get_task_by_id(target.get_thread_group_id()).unwrap_or_else(|| target.clone());
    let path = leader
        .executable_path()
        .or_else(|| target.executable_path())
        .ok_or_else(|| {
            if MOZC_IPC_TRACE_ENABLED {
                crate::println!(
                    "[linux proc-exe] path='{}' selector='{}' global={} leader={} executable missing",
                    source_path,
                    selector,
                    target_id,
                    leader.get_id()
                );
            }
            errno::ENOENT
        })?;
    Ok(ProcExeIdentity {
        target_id,
        leader_id: leader.get_id(),
        path,
    })
}

/// Linux sys_getrandom implementation
///
/// Fills the user buffer with random bytes from the kernel pool.
pub fn sys_getrandom(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return errno::to_result(errno::EIO),
    };

    let buf_ptr = trapframe.get_arg(0);
    let buflen = trapframe.get_arg(1) as usize;
    let flags = trapframe.get_arg(2) as u32;

    trapframe.increment_pc_next(&task);

    // GRND_NONBLOCK, GRND_RANDOM and GRND_INSECURE; the last two exclude
    // each other.
    if flags & !7 != 0 || flags & 6 == 6 {
        return errno::to_result(errno::EINVAL);
    }
    if buflen == 0 {
        return 0;
    }

    let mut total = 0;
    let mut page = [0u8; crate::environment::PAGE_SIZE];
    while total < buflen {
        let chunk = (buflen - total).min(page.len());
        let buffer = &mut page[..chunk];
        let mut bytes_read = crate::random::RandomManager::get_random_bytes(buffer);
        if bytes_read == 0 && (flags & GRND_NONBLOCK) != 0 {
            return if total == 0 {
                errno::to_result(errno::EAGAIN)
            } else {
                total
            };
        }
        if bytes_read < chunk && (flags & GRND_NONBLOCK) == 0 {
            fill_pseudo_random(&mut buffer[bytes_read..]);
            bytes_read = chunk;
        }
        let Some(dst) = buf_ptr.checked_add(total) else {
            return if total == 0 {
                errno::to_result(errno::EFAULT)
            } else {
                total
            };
        };
        if copy_to_user_pagewise(dst, &buffer[..bytes_read], &task) != bytes_read {
            return if total == 0 {
                errno::to_result(errno::EFAULT)
            } else {
                total
            };
        }
        total += bytes_read;
        if bytes_read < chunk {
            break;
        }
    }
    total
}

/// Linux sys_getcwd system call implementation
/// Get current working directory
///
/// Arguments:
/// - buf: Buffer to store the current working directory path
/// - size: Size of the buffer
///
/// Returns:
/// - Number of bytes written to buffer on success
/// - usize::MAX on error
pub fn sys_getcwd(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = mytask().unwrap();
    let buf_ptr = trapframe.get_arg(0);
    let size = trapframe.get_arg(1);
    trapframe.increment_pc_next(&task);

    // Get current working directory from task context
    let cwd = if let Some(vfs) = task.vfs.read().clone() {
        vfs.get_cwd_path()
    } else {
        "/".to_string() // Default to root if no VFS manager
    };
    let cwd_bytes = cwd.as_bytes();

    // Check if buffer is large enough (including null terminator)
    if cwd_bytes.len() + 1 > size {
        return errno::to_result(errno::ERANGE);
    }
    if buf_ptr == 0 {
        return errno::to_result(errno::EFAULT);
    }

    let Some(terminator) = buf_ptr.checked_add(cwd_bytes.len()) else {
        return errno::to_result(errno::EFAULT);
    };
    if copy_to_user_pagewise(buf_ptr, cwd_bytes, &task) != cwd_bytes.len()
        || copy_to_user_pagewise(terminator, &[0], &task) != 1
    {
        return errno::to_result(errno::EFAULT);
    }

    // Return the number of bytes written (including null terminator)
    cwd_bytes.len() + 1
}

/// Linux sys_chdir system call implementation (syscall 49)
/// Change current working directory
///
/// Arguments:
/// - path: Path to the new working directory
///
/// Returns:
/// - 0 on success
/// - Negative Linux errno on failure.
pub fn sys_chdir(_abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EIO),
    };
    trapframe.increment_pc_next(&task);

    let path = match parse_c_string_from_userspace(&task, trapframe.get_arg(0), MAX_PATH_LENGTH) {
        Ok(path) => path,
        Err(crate::library::std::string::StringConversionError::ExceedsMaxLength) => {
            return errno::to_result(errno::ENAMETOOLONG);
        }
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    let vfs = match task.get_vfs() {
        Some(vfs) => vfs,
        None => return errno::to_result(errno::EIO),
    };
    linux_chdir_path(&vfs, &path)
        .map(|_| 0)
        .unwrap_or_else(errno::to_result)
}

/// Linux `fchdir`: restore cwd from an open directory descriptor.
pub fn sys_fchdir(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EIO),
    };
    trapframe.increment_pc_next(&task);
    linux_fchdir(abi, &task, trapframe.get_arg(0) as i32)
        .map(|_| 0)
        .unwrap_or_else(errno::to_result)
}

fn linux_fchdir(abi: &LinuxAbi, task: &crate::task::Task, fd: i32) -> Result<(), usize> {
    if fd < 0 {
        return Err(errno::EBADF);
    }
    let handle = abi.get_handle(fd as usize).ok_or(errno::EBADF)?;
    let object = task.handle_table.get(handle).ok_or(errno::EBADF)?;
    let file = object.as_file().ok_or(errno::ENOTDIR)?;
    let file = file
        .as_any()
        .downcast_ref::<crate::fs::vfs_v2::core::VfsFileObject>()
        .ok_or(errno::ENOTDIR)?;
    let entry = file.get_vfs_entry();
    let vfs = task.get_vfs().ok_or(errno::EIO)?;
    // Keep the open directory's identity, including its mount. Resolving the
    // original pathname again would select the wrong object after a rename.
    vfs.set_cwd(entry.clone(), file.get_mount_point().clone())
        .map_err(|error| errno::from_fs_error(&error))
}

fn linux_chdir_path(vfs: &crate::fs::VfsManager, path: &str) -> Result<(), usize> {
    if path.is_empty() {
        return Err(errno::ENOENT);
    }
    // Preserve ENOENT: Wine uses it to create a missing prefix directory.
    // Returning bare -1 would instead tell glibc that this is EPERM.
    vfs.set_cwd_by_path(path)
        .map_err(|error| errno::from_fs_error(&error))
}

/// Linux `renameat` system call implementation (syscall 38).
///
/// Renames a filesystem entry, resolving relative paths against their
/// respective directory file descriptors.
///
/// # Arguments
///
/// * `abi` - Linux ABI context used to resolve directory file descriptors.
/// * `trapframe` - Trapframe containing `olddirfd`, `oldpath`, `newdirfd`, and
///   `newpath`.
///
/// # Returns
///
/// `0` on success, or a negative Linux errno encoded in `usize` on failure.
pub fn sys_renameat(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    renameat_impl(abi, trapframe, false)
}

fn renameat_impl(abi: &mut LinuxAbi, trapframe: &mut Trapframe, no_replace: bool) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EIO),
    };
    let olddirfd = trapframe.get_arg(0) as i32;
    let oldpath_ptr = trapframe.get_arg(1);
    let newdirfd = trapframe.get_arg(2) as i32;
    let newpath_ptr = trapframe.get_arg(3);

    trapframe.increment_pc_next(&task);

    let old_path = match parse_c_string_from_userspace(&task, oldpath_ptr, MAX_PATH_LENGTH) {
        Ok(path) => remap_shm_path(&path),
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    let new_path = match parse_c_string_from_userspace(&task, newpath_ptr, MAX_PATH_LENGTH) {
        Ok(path) => remap_shm_path(&path),
        Err(_) => return errno::to_result(errno::EFAULT),
    };
    let vfs = match task.vfs.read().clone() {
        Some(vfs) => vfs,
        None => return errno::to_result(errno::EIO),
    };
    let old_absolute_path = match path_at_to_absolute(abi, &task, &vfs, olddirfd, &old_path) {
        Ok(path) => path,
        Err(error) => return errno::to_result(error),
    };
    let new_absolute_path = match path_at_to_absolute(abi, &task, &vfs, newdirfd, &new_path) {
        Ok(path) => path,
        Err(error) => return errno::to_result(error),
    };

    if MOZC_IPC_TRACE_ENABLED && is_mozc_server_task(&task) {
        crate::println!(
            "[linux mozc-fs] renameat task_global={} task_local={} '{}' -> '{}'",
            task.get_id(),
            task.try_get_namespace_id().unwrap_or(0),
            old_absolute_path,
            new_absolute_path
        );
    }

    match vfs.rename_with_no_replace(&old_absolute_path, &new_absolute_path, no_replace) {
        Ok(()) => 0,
        Err(error) => {
            if MOZC_IPC_TRACE_ENABLED && is_mozc_server_task(&task) {
                crate::println!(
                    "[linux mozc-fs] renameat failed kind={:?} message='{}'",
                    error.kind,
                    error.message
                );
            }
            errno::to_result(errno::from_fs_error(&error))
        }
    }
}

// renameat2 flags
const RENAME_NOREPLACE: u32 = 1 << 0; // Don't overwrite target
const RENAME_EXCHANGE: u32 = 1 << 1; // Exchange source and target
#[allow(dead_code)]
const RENAME_WHITEOUT: u32 = 1 << 2; // Create whiteout object

/// Rename relative to directory FDs, optionally refusing to replace a target.
/// Exchange and whiteout operations are not implemented.
pub fn sys_renameat2(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let flags = trapframe.get_arg(4) as u32;
    if flags == 0 || flags == RENAME_NOREPLACE {
        return renameat_impl(abi, trapframe, flags == RENAME_NOREPLACE);
    }

    let task = match mytask() {
        Some(task) => task,
        None => return errno::to_result(errno::EIO),
    };
    trapframe.increment_pc_next(&task);
    if flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE | RENAME_WHITEOUT) != 0
        || (flags & RENAME_EXCHANGE != 0 && flags & (RENAME_NOREPLACE | RENAME_WHITEOUT) != 0)
    {
        return errno::to_result(errno::EINVAL);
    }
    errno::to_result(errno::ENOSYS)
}

/// eventfd2 - create file descriptor for event notification
///
/// # Arguments
/// * `initval` - Initial value of the event counter (unsigned int)
/// * `flags` - Flags (bitwise OR of EFD_CLOEXEC, EFD_NONBLOCK, EFD_SEMAPHORE)
///
/// # Returns
/// * New file descriptor on success
/// * Error code on failure
pub fn sys_eventfd2(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(t) => t,
        None => return errno::to_result(errno::EIO),
    };

    let initval = trapframe.get_arg(0) as u32;
    let flags = trapframe.get_arg(1) as u32;

    trapframe.increment_pc_next(&task);

    // eventfd2 flags
    const EFD_CLOEXEC: u32 = 0o02000000;
    const EFD_NONBLOCK: u32 = 0o00004000;
    const EFD_SEMAPHORE: u32 = 0x00000001;

    // Validate flags (only allow EFD_CLOEXEC, EFD_NONBLOCK, EFD_SEMAPHORE)
    let valid_flags = EFD_CLOEXEC | EFD_NONBLOCK | EFD_SEMAPHORE;
    if flags & !valid_flags != 0 {
        crate::println!("[sys_eventfd2] Invalid flags: 0x{:x}", flags);
        return errno::to_result(errno::EINVAL);
    }

    // Create Counter object
    let counter_obj = crate::ipc::counter::Counter::create_kernel_object(initval, flags);

    // Insert into handle table
    let handle = match task.handle_table.insert(counter_obj) {
        Ok(h) => h,
        Err(_) => return errno::to_result(errno::EMFILE),
    };

    // Allocate file descriptor for the handle
    let fd = match abi.allocate_fd(handle as u32) {
        Ok(fd) => fd,
        Err(_) => {
            let _ = task.handle_table.remove(handle);
            return errno::to_result(errno::EMFILE);
        }
    };

    // Set FD_CLOEXEC if requested
    if (flags & EFD_CLOEXEC) != 0 {
        let _ = abi.set_fd_flags(fd, FD_CLOEXEC);
    }

    // Set O_NONBLOCK if requested (already set in Counter, but also in ABI for consistency)
    if (flags & EFD_NONBLOCK) != 0 {
        let _ = abi.set_file_status_flags(fd, O_NONBLOCK as u32);
    }

    fd
}

#[cfg(test)]
mod tests {
    use super::{
        LinuxStatFs, LinuxTimespec, S_IFDIR, S_IFLNK, S_IFMT, linux_timespec_timeout_ns,
        proc_exe_linux_stat, proc_exe_selector,
    };
    use crate::abi::linux::generic::errno;

    #[test_case]
    fn fcntl_pipe_capacity_changes_the_shared_pipe_and_preserves_failed_shrinks() {
        use crate::ipc::pipe::UnidirectionalPipe;
        let task = alloc::sync::Arc::new(crate::task::Task::new(
            "fcntl-pipe-capacity".into(),
            1,
            crate::task::TaskType::User,
        ));
        crate::task::set_mock_current_task(task.clone());
        let mut abi = crate::abi::linux::generic::LinuxAbi::default();
        let (reader, writer) = UnidirectionalPipe::create_pair(65536);
        writer
            .as_stream()
            .unwrap()
            .write(&alloc::vec![0x5a; 8192])
            .unwrap();
        let read_handle = task.handle_table.insert(reader).unwrap();
        let write_handle = task.handle_table.insert(writer).unwrap();
        let read_fd = abi.allocate_fd(read_handle).unwrap();
        let write_fd = abi.allocate_fd(write_handle).unwrap();
        let mut frame = crate::abi::linux::generic::test_support::syscall_frame(&task);
        for (fd, command, size, expected) in [
            (read_fd, 1031, 4096, errno::to_result(errno::EBUSY)),
            (write_fd, 1032, 0, 65536),
            (read_fd, 1031, 6145, 8192),
            (write_fd, 1032, 0, 8192),
            (read_fd, 1031, 1024 * 1024, 1024 * 1024),
            (
                write_fd,
                1031,
                2 * 1024 * 1024,
                errno::to_result(errno::EPERM),
            ),
            (read_fd, 1032, 0, 1024 * 1024),
            (read_fd, 1031, usize::MAX, errno::to_result(errno::EINVAL)),
        ] {
            frame.set_arg(0, fd);
            frame.set_arg(1, command);
            frame.set_arg(2, size);
            assert_eq!(super::sys_fcntl(&mut abi, &mut frame), expected);
        }
        let mut bytes = alloc::vec![0; 8192];
        assert_eq!(
            task.handle_table
                .get(read_handle)
                .unwrap()
                .as_stream()
                .unwrap()
                .read(&mut bytes)
                .unwrap(),
            8192
        );
        assert!(bytes.iter().all(|byte| *byte == 0x5a));
        frame.set_arg(0, write_fd);
        frame.set_arg(1, 1031);
        frame.set_arg(2, 0);
        assert_eq!(
            super::sys_fcntl(&mut abi, &mut frame),
            crate::environment::PAGE_SIZE
        );
        crate::task::clear_mock_current_task();
    }

    fn wake_epoll_fixture() -> (
        alloc::sync::Arc<crate::task::Task>,
        crate::abi::linux::generic::LinuxAbi,
        crate::arch::Trapframe,
        usize,
        usize,
    ) {
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        let mut task =
            crate::task::Task::new("epoll-wake-lifetime".into(), 1, crate::task::TaskType::User);
        task.set_id(991);
        let task = alloc::sync::Arc::new(task);
        let base = USER_STACK_END - PAGE_SIZE;
        task.allocate_stack_pages(base, 1).unwrap();
        for index in 0..64 {
            crate::library::std::usercopy::copy_to_user(
                &task,
                base + index * 4,
                &0x73u32.to_ne_bytes(),
            )
            .unwrap();
        }
        crate::task::set_mock_current_task(task.clone());
        let mut abi = crate::abi::linux::generic::LinuxAbi::default();
        let object = crate::ipc::counter::Counter::create_kernel_object(0, 0);
        let handle = task.handle_table.insert(object).unwrap();
        let watched = abi.allocate_fd(handle).unwrap();
        let mut frame = crate::arch::Trapframe::new();
        frame.set_pc(base as u64);
        (task, abi, frame, base + 512, watched)
    }
    fn wake_epoll_ctl(
        abi: &mut crate::abi::linux::generic::LinuxAbi,
        frame: &mut crate::arch::Trapframe,
        task: &crate::task::Task,
        address: usize,
        epfd: usize,
        watched: usize,
        operation: i32,
        events: u32,
    ) -> usize {
        let mut bytes = [0; 16];
        bytes[..4].copy_from_slice(&events.to_ne_bytes());
        crate::library::std::usercopy::copy_to_user(task, address, &bytes).unwrap();
        frame.set_arg(0, epfd);
        frame.set_arg(1, operation as usize);
        frame.set_arg(2, watched);
        frame.set_arg(3, address);
        super::sys_epoll_ctl(abi, frame)
    }
    fn poll_epoll_now(
        abi: &mut crate::abi::linux::generic::LinuxAbi,
        task: &crate::task::Task,
        frame: &mut crate::arch::Trapframe,
        epfd: usize,
        address: usize,
    ) -> usize {
        frame.set_arg(0, epfd);
        frame.set_arg(1, address);
        frame.set_arg(2, 1);
        frame.set_arg(3, 0);
        super::epoll_wait_for_task(abi, frame, task)
    }

    #[test_case]
    fn epoll_edge_reports_constant_writable_only_once_until_rearmed() {
        let (task, mut abi, mut frame, address, watched) = wake_epoll_fixture();
        frame.set_arg(0, 0);
        let epfd = super::sys_epoll_create1(&mut abi, &mut frame);
        let events = super::EPOLLOUT | super::EPOLLET;
        assert_eq!(
            wake_epoll_ctl(
                &mut abi, &mut frame, &task, address, epfd, watched, 1, events
            ),
            0
        );
        assert_eq!(
            poll_epoll_now(&mut abi, &task, &mut frame, epfd, address + 64),
            1
        );
        assert_eq!(
            poll_epoll_now(&mut abi, &task, &mut frame, epfd, address + 64),
            0
        );
        assert_eq!(
            wake_epoll_ctl(
                &mut abi, &mut frame, &task, address, epfd, watched, 3, events
            ),
            0
        );
        assert_eq!(
            poll_epoll_now(&mut abi, &task, &mut frame, epfd, address + 64),
            1
        );
        drop(abi);
        crate::task::clear_mock_current_task();
    }

    #[test_case]
    fn epoll_edge_retains_events_that_arrive_between_waits() {
        let (task, mut abi, mut frame, address, watched) = wake_epoll_fixture();
        let object = task
            .handle_table
            .get(abi.get_handle(watched).unwrap())
            .unwrap();
        let stream = object.as_stream().unwrap();
        frame.set_arg(0, 0);
        let epfd = super::sys_epoll_create1(&mut abi, &mut frame);
        assert_eq!(
            wake_epoll_ctl(
                &mut abi,
                &mut frame,
                &task,
                address,
                epfd,
                watched,
                1,
                super::EPOLLIN | super::EPOLLET
            ),
            0
        );
        assert_eq!(
            poll_epoll_now(&mut abi, &task, &mut frame, epfd, address + 64),
            0
        );
        stream.write(&1u64.to_ne_bytes()).unwrap();
        assert_eq!(
            poll_epoll_now(&mut abi, &task, &mut frame, epfd, address + 64),
            1
        );
        assert_eq!(
            poll_epoll_now(&mut abi, &task, &mut frame, epfd, address + 64),
            0
        );
        stream.read(&mut [0; 8]).unwrap();
        stream.write(&1u64.to_ne_bytes()).unwrap();
        // The level is readable on both scans; the producer notification,
        // rather than observing an empty counter, must preserve this edge.
        assert_eq!(
            poll_epoll_now(&mut abi, &task, &mut frame, epfd, address + 64),
            1
        );
        assert_eq!(
            poll_epoll_now(&mut abi, &task, &mut frame, epfd, address + 64),
            0
        );
        drop(abi);
        crate::task::clear_mock_current_task();
    }

    #[test_case]
    fn epoll_oneshot_is_shared_and_modify_rearms_a_ready_descriptor() {
        let (task, mut abi, mut frame, address, watched) = wake_epoll_fixture();
        frame.set_arg(0, 0);
        let epfd = super::sys_epoll_create1(&mut abi, &mut frame);
        let events = super::EPOLLOUT | super::EPOLLONESHOT;
        assert_eq!(
            wake_epoll_ctl(
                &mut abi, &mut frame, &task, address, epfd, watched, 1, events
            ),
            0
        );
        let mut shared = abi.clone();
        assert_eq!(
            poll_epoll_now(&mut abi, &task, &mut frame, epfd, address + 64),
            1
        );
        assert_eq!(
            poll_epoll_now(&mut shared, &task, &mut frame, epfd, address + 64),
            0
        );
        assert_eq!(
            wake_epoll_ctl(
                &mut shared,
                &mut frame,
                &task,
                address,
                epfd,
                watched,
                3,
                events
            ),
            0
        );
        assert_eq!(
            poll_epoll_now(&mut abi, &task, &mut frame, epfd, address + 64),
            1
        );
        drop(shared);
        drop(abi);
        crate::task::clear_mock_current_task();
    }
    #[test_case]
    fn epoll_wakeup_modify_delete_and_unprivileged_registration_control_real_inhibitors() {
        let before = crate::system_power::wake::snapshot().inhibitors;
        let (task, mut abi, mut frame, address, watched) = wake_epoll_fixture();
        frame.set_arg(0, 0);
        let epfd = super::sys_epoll_create1(&mut abi, &mut frame);
        for (op, events, expected) in [
            (1, super::EPOLLIN | super::EPOLLWAKEUP, before + 1),
            (3, super::EPOLLIN, before),
            (3, super::EPOLLIN | super::EPOLLWAKEUP, before + 1),
            (2, 0, before),
        ] {
            assert_eq!(
                wake_epoll_ctl(
                    &mut abi, &mut frame, &task, address, epfd, watched, op, events
                ),
                0
            );
            assert_eq!(crate::system_power::wake::snapshot().inhibitors, expected);
        }
        task.credentials.write().set_authority(0, 0).unwrap();
        assert_eq!(
            wake_epoll_ctl(
                &mut abi,
                &mut frame,
                &task,
                address,
                epfd,
                watched,
                1,
                super::EPOLLIN | super::EPOLLWAKEUP
            ),
            0
        );
        assert_eq!(crate::system_power::wake::snapshot().inhibitors, before);
        drop(abi);
        crate::task::clear_mock_current_task();
    }
    #[test_case]
    fn epoll_wakeup_lifetime_survives_dup_fork_and_exec_and_releases_on_last_close() {
        let before = crate::system_power::wake::snapshot().inhibitors;
        let (task, mut abi, mut frame, address, watched) = wake_epoll_fixture();
        frame.set_arg(0, 0);
        let epfd = super::sys_epoll_create1(&mut abi, &mut frame);
        assert_eq!(
            wake_epoll_ctl(
                &mut abi,
                &mut frame,
                &task,
                address,
                epfd,
                watched,
                1,
                super::EPOLLIN | super::EPOLLWAKEUP
            ),
            0
        );
        let duplicate = super::duplicate_epoll_fd(&mut abi, epfd, 10, false);
        assert_eq!(duplicate, 10);
        abi.remove_fd(epfd);
        assert_eq!(crate::system_power::wake::snapshot().inhibitors, before + 1);
        let mut child = abi.clone();
        child.unshare_fd_table();
        abi.remove_fd(duplicate);
        drop(abi);
        assert_eq!(crate::system_power::wake::snapshot().inhibitors, before + 1);
        let mut image = crate::abi::linux::generic::LinuxAbi::default();
        image.prepare_exec_fds(Some(&child), &task);
        assert!(image.get_handle(duplicate).is_some());
        child.set_fd_flags(duplicate, super::FD_CLOEXEC).unwrap();
        let mut closed_image = crate::abi::linux::generic::LinuxAbi::default();
        closed_image.prepare_exec_fds(Some(&child), &task);
        assert!(closed_image.get_handle(duplicate).is_none());
        drop(child);
        assert_eq!(crate::system_power::wake::snapshot().inhibitors, before + 1);
        drop(image);
        assert_eq!(crate::system_power::wake::snapshot().inhibitors, before);
        drop(closed_image);
        crate::task::clear_mock_current_task();
    }

    #[test_case]
    fn stream_read_retries_would_block_and_propagates_interruptions() {
        use crate::object::capability::{StreamError, StreamOps};
        use core::sync::atomic::{AtomicUsize, Ordering};

        struct DelayedByte(AtomicUsize);
        impl StreamOps for DelayedByte {
            fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
                if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
                    return Err(StreamError::WouldBlock);
                }
                buffer[0] = 42;
                Ok(1)
            }
            fn write(&self, _: &[u8]) -> Result<usize, StreamError> {
                Err(StreamError::NotSupported)
            }
        }

        struct ExpiredDeadline;
        impl StreamOps for ExpiredDeadline {
            fn read(&self, _: &mut [u8]) -> Result<usize, StreamError> {
                Err(StreamError::TimedOut)
            }
            fn write(&self, _: &[u8]) -> Result<usize, StreamError> {
                Err(StreamError::NotSupported)
            }
        }

        let mut buffer = [0];
        let stream = DelayedByte(AtomicUsize::new(0));
        let mut waits = 0;
        assert_eq!(
            super::read_stream_retry(&stream, &mut buffer, false, || {
                waits += 1;
                Ok(())
            })
            .unwrap(),
            1
        );
        assert_eq!(waits, 1);
        assert_eq!(buffer, [42]);

        let stream = DelayedByte(AtomicUsize::new(0));
        assert!(matches!(
            super::read_stream_retry(&stream, &mut buffer, true, || panic!("must not wait")),
            Err(StreamError::WouldBlock)
        ));
        let stream = DelayedByte(AtomicUsize::new(0));
        assert!(matches!(
            super::read_stream_retry(&stream, &mut buffer, false, || Err(
                StreamError::Interrupted
            )),
            Err(StreamError::Interrupted)
        ));
        assert_eq!(stream.0.load(Ordering::Relaxed), 1);

        let expired = ExpiredDeadline;
        assert!(matches!(
            super::read_stream_retry(&expired, &mut buffer, false, || panic!(
                "an expired deadline must not retry"
            )),
            Err(StreamError::TimedOut)
        ));
        assert_eq!(
            super::stream_error_to_errno(StreamError::TimedOut),
            errno::EAGAIN
        );
    }

    #[cfg(target_arch = "aarch64")]
    #[test_case]
    fn cross_page_read_preserves_would_block_instead_of_eof() {
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::object::capability::StreamError;
        use crate::task::{Task, TaskType};

        let task = Task::new("read-would-block-pages".into(), 0, TaskType::User);
        let base = USER_STACK_END - 2 * PAGE_SIZE;
        task.allocate_stack_pages(base, 2).unwrap();
        assert_eq!(
            super::read_stream_to_user(
                |_| Err(StreamError::WouldBlock),
                &task,
                base + 16,
                PAGE_SIZE,
            ),
            Err(errno::EAGAIN)
        );
    }

    #[cfg(target_arch = "aarch64")]
    #[test_case]
    fn linux_poll_waits_return_to_dispatch_pending_interrupt_and_kill() {
        use crate::abi::linux::generic::LinuxAbi;
        use crate::arch::Trapframe;
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::ipc::{
            UnidirectionalPipe,
            event::{Event, ProcessControlType},
        };
        use crate::library::std::usercopy::copy_to_user;
        use crate::task::{Task, TaskType};

        let task = Task::new("linux-poll-interrupt".into(), 0, TaskType::User);
        let base = USER_STACK_END - PAGE_SIZE;
        task.allocate_stack_pages(base, 1).unwrap();
        let mut abi = LinuxAbi::default();
        let mut read_fds = alloc::vec::Vec::new();
        for _ in 0..2 {
            let (reader, writer) = UnidirectionalPipe::create_pair(4096);
            let handle = task.handle_table.insert(reader).unwrap();
            read_fds.push(abi.allocate_fd(handle).unwrap());
            // Retain the writer: EOF would make the read end immediately ready.
            task.handle_table.insert(writer).unwrap();
        }
        let epoll = super::EPOLL_HANDLE_BASE
            | super::NEXT_EPOLL_HANDLE_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let epfd = abi.allocate_fd(epoll).unwrap();
        copy_to_user(&task, base + 128, &[0u8; 16]).unwrap(); // zero timeout
        for control in [ProcessControlType::Interrupt, ProcessControlType::Kill] {
            task.event_queue
                .lock()
                .enqueue(Event::immediate_process_control(0, control));
            for count in 0..=2 {
                let mut records = alloc::vec::Vec::new();
                let mut mask = 0u64;
                for fd in read_fds.iter().take(count) {
                    records.extend_from_slice(&(*fd as i32).to_ne_bytes());
                    records.extend_from_slice(&1i16.to_ne_bytes()); // POLLIN
                    records.extend_from_slice(&0i16.to_ne_bytes());
                    mask |= 1u64 << *fd;
                }
                copy_to_user(&task, base, &records).unwrap();
                for zero_timeout in [true, false] {
                    let expected = if zero_timeout {
                        0
                    } else {
                        errno::to_result(errno::EINTR)
                    };
                    let mut frame = Trapframe::new();
                    frame.set_arg(0, base);
                    frame.set_arg(1, count);
                    frame.set_arg(2, if zero_timeout { base + 128 } else { 0 });
                    assert_eq!(super::ppoll_for_task(&mut abi, &mut frame, &task), expected);
                    copy_to_user(&task, base + 64, &mask.to_ne_bytes()).unwrap();
                    let mut frame = Trapframe::new();
                    frame.set_arg(
                        0,
                        if count == 0 {
                            0
                        } else {
                            read_fds[count - 1] + 1
                        },
                    );
                    frame.set_arg(1, base + 64);
                    frame.set_arg(4, if zero_timeout { base + 128 } else { 0 });
                    assert_eq!(
                        super::pselect6_for_task(&mut abi, &mut frame, &task),
                        expected
                    );
                    let mut frame = Trapframe::new();
                    frame.set_arg(0, epfd);
                    frame.set_arg(1, base + 192);
                    frame.set_arg(2, 1);
                    frame.set_arg(3, if zero_timeout { 0 } else { usize::MAX });
                    assert_eq!(
                        super::epoll_wait_for_task(&mut abi, &mut frame, &task),
                        expected
                    );
                    // Poll must leave the event queued for ABI handler dispatch.
                    assert!(task.has_pending_process_control());
                }
            }
            task.event_queue.lock().dequeue();
        }
        abi.remove_fd(epfd);
    }

    #[cfg(target_arch = "aarch64")]
    #[test_case]
    fn write_serializes_a_large_relro_without_an_artificial_short_result() {
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::fs::FileType;
        use crate::fs::vfs_v2::{
            core::FileSystemOperations, drivers::tmpfs::TmpFS, manager::VfsManager,
        };
        use crate::library::std::usercopy::copy_to_user;
        use crate::task::{Task, TaskType};
        use alloc::sync::Arc;

        // The verified stock WebView's PT_GNU_RELRO spans this many bytes.
        const LENGTH: usize = 4_476_928;
        let task = Arc::new(Task::new("write-large-relro".into(), 0, TaskType::User));
        let pages = LENGTH / PAGE_SIZE + 1;
        let base = USER_STACK_END - pages * PAGE_SIZE;
        task.allocate_stack_pages(base, pages).unwrap();
        let address = base + 17;
        for offset in (0..LENGTH).step_by(PAGE_SIZE) {
            let bytes = [((offset / PAGE_SIZE) % 251) as u8; PAGE_SIZE];
            copy_to_user(&task, address + offset, &bytes).unwrap();
        }
        let fs = TmpFS::new(0);
        fs.create(
            &fs.root_node(),
            &"relro".into(),
            FileType::RegularFile,
            0o600,
        )
        .unwrap();
        let view = VfsManager::new_with_root(fs);
        let object = view.open("/relro", 2).unwrap();
        let handle = task.handle_table.insert(object.clone()).unwrap();
        let mut abi = crate::abi::linux::generic::LinuxAbi::default();
        let fd = abi.allocate_fd(handle).unwrap();
        crate::task::set_mock_current_task(task.clone());
        let mut frame = crate::abi::linux::generic::test_support::syscall_frame(&task);
        frame.set_arg(0, fd);
        frame.set_arg(1, address);
        frame.set_arg(2, LENGTH);
        assert_eq!(super::sys_write(&mut abi, &mut frame), LENGTH);
        crate::task::clear_mock_current_task();
        let file = object.as_file().unwrap();
        assert_eq!(file.metadata().unwrap().size, LENGTH);
        for offset in (0..LENGTH).step_by(PAGE_SIZE) {
            let mut bytes = [0; 4];
            assert_eq!(file.read_at(offset as u64, &mut bytes).unwrap(), 4);
            assert_eq!(bytes, [((offset / PAGE_SIZE) % 251) as u8; 4]);
        }
        assert_eq!(
            file.seek(crate::object::capability::SeekFrom::Current(0))
                .unwrap(),
            LENGTH as u64
        );
    }

    #[cfg(target_arch = "aarch64")]
    #[test_case]
    fn pipe_read_across_user_pages_returns_available_reply_without_second_wait() {
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::ipc::{UnidirectionalPipe, pipe::PipeObject};
        use crate::object::capability::StreamOps;
        use crate::task::{Task, TaskType};
        let task = Task::new("pipe-read-pages".into(), 0, TaskType::User);
        let base = USER_STACK_END - 2 * PAGE_SIZE;
        task.allocate_stack_pages(base, 2).unwrap();
        let address = base + PAGE_SIZE - 16;
        let (reader, writer) = UnidirectionalPipe::create_pair_raw(4096);
        writer.write(&[42; 16]).unwrap();
        // Keep the writer open: reading again after the first 16 bytes would
        // wait indefinitely. The destination has room for another 48 bytes.
        assert_eq!(
            super::read_stream_to_user(|buffer| reader.read(buffer), &task, address, 64).unwrap(),
            16
        );
        let mut bytes = [0u8; 16];
        crate::library::std::usercopy::copy_from_user(&task, address, &mut bytes).unwrap();
        assert_eq!(bytes, [42; 16]);
        assert_eq!(reader.available_bytes(), 0);
    }

    #[cfg(target_arch = "aarch64")]
    #[test_case]
    fn stream_read_leaves_mapping_transaction_available_during_io() {
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::library::std::usercopy::{copy_from_user, copy_to_user};
        use crate::task::{Task, TaskType};

        let task = Task::new("stream-read-transaction".into(), 0, TaskType::User);
        let address = USER_STACK_END - PAGE_SIZE;
        task.allocate_stack_pages(address, 1).unwrap();
        let amount = super::read_stream_to_user(
            |buffer| {
                copy_to_user(&task, address + 8, &[0x5a]).unwrap();
                buffer[0] = 0x31;
                Ok(1)
            },
            &task,
            address,
            1,
        )
        .unwrap();
        assert_eq!(amount, 1);
        let mut result = [0; 9];
        copy_from_user(&task, address, &mut result).unwrap();
        assert_eq!(result[0], 0x31);
        assert_eq!(result[8], 0x5a);
    }

    #[test_case]
    fn vfs_stat_identity_is_nonzero_stable_across_views_and_distinct_between_filesystems() {
        use crate::fs::FileType;
        use crate::fs::vfs_v2::{
            core::FileSystemOperations, drivers::tmpfs::TmpFS, manager::VfsManager,
        };
        let first = TmpFS::new(0);
        let second = TmpFS::new(0);
        let mut identities = alloc::vec::Vec::new();
        for filesystem in [&first, &second] {
            let node = filesystem
                .create(
                    &filesystem.root_node(),
                    &"library.so".into(),
                    FileType::RegularFile,
                    0o644,
                )
                .unwrap();
            let metadata = node.metadata().unwrap();
            let mut path_stat = super::LinuxStat::from_metadata(&metadata);
            super::apply_node_attributes(&mut path_stat, &metadata, node.as_ref()).unwrap();
            assert!(path_stat.st_dev > 2 && path_stat.st_ino != 0);
            let identity = (path_stat.st_dev, path_stat.st_ino);
            for _ in 0..2 {
                let view = VfsManager::new_with_root((*filesystem).clone());
                let opened = view.open("/library.so", 0).unwrap();
                // A duplicated kernel object retains the same open description.
                for object in [opened.clone(), opened] {
                    let (stat, birthtime) = super::stat_from_object(&object, 17).unwrap();
                    assert_eq!((stat.st_dev, stat.st_ino), identity);
                    let mut statx = unsafe { core::mem::zeroed::<super::LinuxStatx>() };
                    super::fill_statx_from_stat(
                        &mut statx,
                        &stat,
                        birthtime,
                        super::STATX_BASIC_STATS,
                    );
                    let major = statx.stx_dev_major as u64;
                    let minor = statx.stx_dev_minor as u64;
                    let device = (minor & 0xff)
                        | ((major & 0xfff) << 8)
                        | ((minor & 0xffff_ff00) << 12)
                        | ((major & 0xffff_f000) << 32);
                    assert_eq!(device, identity.0);
                    assert_eq!(statx.stx_ino, identity.1);
                }
            }
            identities.push(identity);
        }
        assert_ne!(identities[0].0, identities[1].0);
        assert_eq!(
            super::filesystem_device(u64::MAX),
            Err(super::errno::EOVERFLOW)
        );
        assert_eq!(
            super::filesystem_device(u64::MAX - 1),
            Err(super::errno::EOVERFLOW)
        );
    }

    #[test_case]
    fn device_stat_identity_matches_path_reopens_and_duplicates() {
        use crate::device::{DeviceType, char::mockchar::MockCharDevice, manager::DeviceManager};
        use crate::fs::vfs_v2::{core::VfsNode, drivers::devfs::DevNode};
        use crate::fs::{DeviceFileInfo, FileType};
        use crate::object::KernelObject;
        use alloc::sync::Arc;

        let manager = DeviceManager::new_for_test();
        let mut identities = alloc::vec::Vec::new();
        for name in ["null", "terminal"] {
            let id = manager.register_device(Arc::new(MockCharDevice::new(name)));
            let node = DevNode::new_device_file(
                name.into(),
                FileType::CharDevice(DeviceFileInfo {
                    device_id: id,
                    device_type: DeviceType::Char,
                }),
                id as u64,
            );
            node.set_device_manager(&manager);
            let path_stat = super::LinuxStat::from_metadata(&node.metadata().unwrap());
            let first = KernelObject::from_file_object(node.open().unwrap());
            let reopened = KernelObject::from_file_object(node.open().unwrap());
            for (handle, object) in [(0, first.clone()), (27, first), (91, reopened)] {
                let (fd_stat, birthtime) = super::stat_from_object(&object, handle).unwrap();
                assert_eq!(fd_stat.st_mode & super::S_IFMT, super::S_IFCHR);
                assert_eq!(fd_stat.st_rdev, path_stat.st_rdev);
                assert_eq!(fd_stat.st_rdev, id as u64);
                let mut statx = unsafe { core::mem::zeroed::<super::LinuxStatx>() };
                super::fill_statx_from_stat(
                    &mut statx,
                    &fd_stat,
                    birthtime,
                    super::STATX_BASIC_STATS,
                );
                assert_eq!(statx.stx_rdev_major, 0);
                assert_eq!(statx.stx_rdev_minor, id as u32);
            }
            identities.push(path_stat.st_rdev);
        }
        // This is the device comparison Wine uses to suppress stderr logging.
        assert_ne!(identities[0], identities[1]);
    }

    #[cfg(feature = "network")]
    #[test_case]
    fn socket_fionbio_updates_linux_status_flags_and_validates_user_pointer() {
        use crate::abi::linux::generic::LinuxAbi;
        use crate::environment::{PAGE_SIZE, USER_STACK_END};
        use crate::library::std::usercopy::copy_to_user;
        use crate::object::KernelObject;
        use crate::task::{Task, TaskType};

        let task = Task::new("linux-fionbio".into(), 0, TaskType::User);
        let base = USER_STACK_END - 2 * PAGE_SIZE;
        task.allocate_stack_pages(base, 2).unwrap();
        // Exercise an unaligned int spanning two user pages.
        let arg = base + PAGE_SIZE - 2;
        let socket = crate::network::tcp::TcpSocket::new(alloc::sync::Weak::new());
        let object = KernelObject::from_socket_object(socket);
        let selectable = object.as_selectable().unwrap();
        let handle = task.handle_table.insert(object.clone()).unwrap();
        let mut abi = LinuxAbi::default();
        let fd = abi.allocate_fd(handle).unwrap();
        abi.set_file_status_flags(fd, 2).unwrap(); // O_RDWR must survive.
        let mut frame = crate::arch::Trapframe::new();
        for enabled in [1i32, 0, -1] {
            copy_to_user(&task, arg, &enabled.to_ne_bytes()).unwrap();
            assert_eq!(
                super::ioctl_for_task(&mut abi, &mut frame, &task, fd, 0x5421, arg),
                0
            );
            assert_eq!(selectable.is_nonblocking(), enabled != 0);
            assert_eq!(
                abi.get_file_status_flags(fd),
                Some(
                    2 | if enabled != 0 {
                        super::O_NONBLOCK as u32
                    } else {
                        0
                    }
                )
            );
        }
        let flags = abi.get_file_status_flags(fd);
        assert_eq!(
            super::ioctl_for_task(&mut abi, &mut frame, &task, fd, 0x5421, 0),
            errno::to_result(errno::EFAULT)
        );
        assert_eq!(abi.get_file_status_flags(fd), flags);
        assert!(selectable.is_nonblocking());
    }

    #[test_case]
    fn pipe_descriptor_stat_identifies_both_ends_and_duplicates_as_one_fifo() {
        use crate::abi::linux::generic::LinuxAbi;
        use crate::ipc::UnidirectionalPipe;
        use crate::task::{Task, TaskType};

        let task = Task::new("linux-pipe-stat".into(), 0, TaskType::User);
        let mut abi = LinuxAbi::default();
        let (reader, writer) = UnidirectionalPipe::create_pair(4096);
        let duplicate = reader.clone();
        let mut identity = None;
        for object in [reader, writer, duplicate] {
            // Pipes have no FileObject capability; this was the EPERM path.
            assert!(object.as_file().is_none());
            let handle = task.handle_table.insert(object).unwrap();
            let fd = abi.allocate_fd(handle).unwrap();
            let (stat, birthtime) = super::stat_from_fd(&abi, &task, fd).unwrap();
            assert_eq!(stat.st_mode & super::S_IFMT, super::S_IFIFO);
            assert_eq!(stat.st_mode & 0o777, 0o600);
            assert_eq!(stat.st_size, 0);
            assert_eq!(stat.st_rdev, 0);
            assert_eq!(stat.st_nlink, 1);
            let current = (stat.st_dev, stat.st_ino);
            if let Some(previous) = identity {
                assert_eq!(current, previous);
            }
            identity = Some(current);
            let mut statx = unsafe { core::mem::zeroed::<super::LinuxStatx>() };
            super::fill_statx_from_stat(&mut statx, &stat, birthtime, super::STATX_BASIC_STATS);
            assert_eq!(statx.stx_mode as u32 & super::S_IFMT, super::S_IFIFO);
            assert_eq!(statx.stx_ino, stat.st_ino);
            abi.remove_fd(fd);
            task.handle_table.remove(handle);
            assert!(matches!(
                super::stat_from_fd(&abi, &task, fd),
                Err(errno::EBADF)
            ));
        }
        let (other, _) = UnidirectionalPipe::create_pair(4096);
        let (stat, _) = super::stat_from_object(&other, 0).unwrap();
        assert_ne!(Some((stat.st_dev, stat.st_ino)), identity);
    }

    #[test_case]
    fn linux_opendir_and_receive_only_evdev_use_native_flags() {
        use super::{
            O_CLOEXEC, O_DIRECTORY, O_LARGEFILE, O_NONBLOCK, copy_from_user_pagewise,
            native_open_flags, open_from_evdev_compatible, read_linux_dirents_to_user,
        };
        use crate::device::input::virtual_device::InputEndpoint;
        use crate::fs::{
            FileType,
            vfs_v2::{
                capability_files::{CapabilityFiles, Export},
                manager::VfsManager,
            },
        };
        use crate::object::capability::StreamError;
        let vfs = VfsManager::new();
        vfs.create_dir("/input").unwrap();
        let (_, receiver) = InputEndpoint::pair(1, 0, 0).unwrap();
        let input = CapabilityFiles::new(alloc::vec![
            Export::new("event0".into(), receiver, 1).unwrap()
        ])
        .unwrap();
        vfs.mount(input, "/input", 0).unwrap();
        let (root, mount) = vfs.resolve_path("/").unwrap();
        let flags = native_open_flags(O_DIRECTORY | O_CLOEXEC | O_NONBLOCK | O_LARGEFILE);
        assert_eq!(
            flags & scarlet_abi::fs::VFS_O_DIRECTORY,
            scarlet_abi::fs::VFS_O_DIRECTORY
        );
        let directory = vfs.open_from(&root, &mount, "/input", flags).unwrap();
        let task = crate::task::new_user_task("published-opendir".into(), 1);
        let address = crate::environment::USER_STACK_END - crate::environment::PAGE_SIZE;
        task.allocate_stack_pages(address, 1).unwrap();
        assert_eq!(
            read_linux_dirents_to_user(directory.as_stream().unwrap(), &task, address, 1024),
            Ok(32)
        );
        let mut entry = [0; 32];
        assert_eq!(copy_from_user_pagewise(&mut entry, address, &task), 32);
        assert_eq!(&entry[19..26], b"event0\0");

        let object = open_from_evdev_compatible(
            &vfs,
            &root,
            &mount,
            "/input/event0",
            scarlet_abi::fs::VFS_O_RDWR,
        )
        .unwrap();
        assert!(crate::abi::linux::device::evdev::is_receive_only_input(
            &object
        ));
        let object = crate::abi::linux::device::evdev::wrap(object);
        assert!(matches!(
            object.as_file().unwrap().write(&[0; 16]),
            Err(StreamError::PermissionDenied)
        ));

        vfs.create_file("/ordinary", FileType::RegularFile).unwrap();
        let source = match vfs.open("/ordinary", 0).unwrap() {
            crate::object::KernelObject::File(file) => file,
            _ => panic!("ordinary source must be a file"),
        };
        let ordinary =
            CapabilityFiles::new(alloc::vec![Export::new("data".into(), source, 1).unwrap()])
                .unwrap();
        vfs.create_dir("/published").unwrap();
        vfs.mount(ordinary, "/published", 0).unwrap();
        assert_eq!(
            open_from_evdev_compatible(
                &vfs,
                &root,
                &mount,
                "/published/data",
                scarlet_abi::fs::VFS_O_RDWR
            )
            .err()
            .unwrap()
            .kind,
            crate::fs::FileSystemErrorKind::PermissionDenied
        );
    }

    #[test_case]
    fn getdents_records_cross_noncontiguous_pages_and_reach_eof() {
        use crate::environment::PAGE_SIZE;
        use crate::mem::page::ContiguousPages;
        use crate::object::capability::stream::{StreamError, StreamOps};
        use crate::vm::vmem::{MemoryArea, PhysicalMemoryArea, VirtualMemoryMap};
        use core::sync::atomic::{AtomicUsize, Ordering};

        struct Entries(AtomicUsize);
        impl StreamOps for Entries {
            fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
                let index = self.0.fetch_add(1, Ordering::Relaxed);
                if index >= 3 {
                    return Ok(0);
                }
                let entry =
                    crate::fs::DirectoryEntry::from_internal(&crate::fs::DirectoryEntryInternal {
                        name: alloc::format!("asset-{index}"),
                        file_type: crate::fs::FileType::Directory,
                        size: 0,
                        file_id: index as u64 + 10,
                        metadata: None,
                    });
                let bytes = unsafe {
                    core::slice::from_raw_parts(
                        (&entry as *const crate::fs::DirectoryEntry).cast::<u8>(),
                        core::mem::size_of_val(&entry),
                    )
                };
                buffer[..bytes.len()].copy_from_slice(bytes);
                Ok(bytes.len())
            }
            fn write(&self, _: &[u8]) -> Result<usize, StreamError> {
                Err(StreamError::NotSupported)
            }
        }
        let pages = ContiguousPages::new(3).unwrap();
        let task = crate::task::new_user_task("dirent-cross-page".into(), 1);
        let base = 0x20_000;
        for (virtual_page, physical_page) in [(0, 0), (1, 2)] {
            let va = base + virtual_page * PAGE_SIZE;
            let pa = pages.as_paddr() + (physical_page * PAGE_SIZE) as u64;
            task.vm_manager
                .add_memory_map(VirtualMemoryMap::new(
                    PhysicalMemoryArea::new(pa, pa + PAGE_SIZE as u64 - 1),
                    MemoryArea::new(va, va + PAGE_SIZE - 1),
                    0x0b, // Read | Write | User
                    false,
                    None,
                ))
                .unwrap();
        }
        let address = base + PAGE_SIZE - 17;
        let entries = Entries(AtomicUsize::new(0));
        let size = super::read_linux_dirents_to_user(&entries, &task, address, 1024).unwrap();
        let mut bytes = [0u8; 96];
        assert_eq!(size, bytes.len());
        assert_eq!(
            super::copy_from_user_pagewise(&mut bytes, address, &task),
            size
        );
        for (index, record) in bytes.chunks_exact(32).enumerate() {
            assert_eq!(
                u64::from_ne_bytes(record[..8].try_into().unwrap()),
                index as u64 + 10
            );
            assert_eq!(u16::from_ne_bytes(record[16..18].try_into().unwrap()), 32);
            assert_eq!(record[18], 4); // Linux DT_DIR
            assert_eq!(&record[19..26], alloc::format!("asset-{index}").as_bytes());
            assert!(record[26..].iter().all(|byte| *byte == 0));
        }
        // The physical page between the two user pages must remain untouched.
        let gap = unsafe {
            core::slice::from_raw_parts(pages.as_ptr().cast::<u8>().add(PAGE_SIZE), PAGE_SIZE)
        };
        assert!(gap.iter().all(|byte| *byte == 0));
        assert_eq!(
            super::read_linux_dirents_to_user(&entries, &task, address, 1024),
            Ok(0)
        );
        let entries = Entries(AtomicUsize::new(0));
        assert_eq!(
            super::read_linux_dirents_to_user(&entries, &task, 0, 1024),
            Err(errno::EFAULT)
        );
    }

    #[test_case]
    fn fchdir_uses_open_directory_identity_and_rejects_invalid_descriptors() {
        use crate::abi::linux::generic::LinuxAbi;
        use crate::task::{Task, TaskType};
        use alloc::sync::Arc;

        let task = Task::new("linux-fchdir".into(), 0, TaskType::User);
        let vfs = Arc::new(crate::fs::VfsManager::new());
        *task.vfs.write() = Some(vfs.clone());
        vfs.create_dir("/prefix").unwrap();
        vfs.create_dir("/server").unwrap();
        vfs.create_file("/prefix/marker", crate::fs::FileType::RegularFile)
            .unwrap();
        let directory = vfs.open("/prefix", 0).unwrap();
        let original_entry = directory
            .as_file()
            .unwrap()
            .as_any()
            .downcast_ref::<crate::fs::vfs_v2::core::VfsFileObject>()
            .unwrap()
            .get_vfs_entry()
            .clone();
        let directory_handle = task.handle_table.insert(directory).unwrap();
        let mut abi = LinuxAbi::default();
        let directory_fd = abi.allocate_fd(directory_handle).unwrap() as i32;
        let file_handle = task
            .handle_table
            .insert(vfs.open("/prefix/marker", 0).unwrap())
            .unwrap();
        let file_fd = abi.allocate_fd(file_handle).unwrap() as i32;
        vfs.set_cwd_by_path("/server").unwrap();

        assert_eq!(super::linux_fchdir(&abi, &task, -1), Err(errno::EBADF));
        assert_eq!(super::linux_fchdir(&abi, &task, 1000), Err(errno::EBADF));
        assert_eq!(
            super::linux_fchdir(&abi, &task, file_fd),
            Err(errno::ENOTDIR)
        );
        assert_eq!(vfs.get_cwd_path(), "/server");

        vfs.rename("/prefix", "/renamed").unwrap();
        vfs.create_dir("/prefix").unwrap();
        assert_eq!(super::linux_fchdir(&abi, &task, directory_fd), Ok(()));
        let (cwd, _) = vfs.get_cwd().unwrap();
        assert!(Arc::ptr_eq(&cwd, &original_entry));
        assert!(vfs.resolve_path("marker").is_ok());
    }

    #[test_case]
    fn chdir_preserves_missing_prefix_error_and_cwd_on_failure() {
        let vfs = crate::fs::VfsManager::new();
        vfs.create_dir("/root").unwrap();
        vfs.set_cwd_by_path("/root").unwrap();
        assert_eq!(super::linux_chdir_path(&vfs, ".wine"), Err(errno::ENOENT));
        assert_eq!(vfs.get_cwd_path(), "/root");
        // The first-run Wine sequence must be able to recover by mkdir.
        vfs.create_dir("/root/.wine").unwrap();
        assert_eq!(super::linux_chdir_path(&vfs, ".wine"), Ok(()));
        assert_eq!(vfs.get_cwd_path(), "/root/.wine");
        vfs.create_file("/root/file", crate::fs::FileType::RegularFile)
            .unwrap();
        assert_eq!(
            super::linux_chdir_path(&vfs, "/root/file"),
            Err(errno::ENOTDIR)
        );
        assert_eq!(super::linux_chdir_path(&vfs, ""), Err(errno::ENOENT));
        assert_eq!(vfs.get_cwd_path(), "/root/.wine");
    }

    #[test_case]
    fn access_checks_existence_and_final_symlink_in_the_selected_view() {
        let vfs = crate::fs::VfsManager::new();
        vfs.create_dir("/data").unwrap();
        vfs.create_file(
            "/dangling",
            crate::fs::FileType::SymbolicLink("/absent".into()),
        )
        .unwrap();
        assert_eq!(super::linux_access_path(&vfs, "/data", 0, 0), Ok(()));
        assert_eq!(
            super::linux_access_path(&vfs, "/absent", 0, 0),
            Err(errno::ENOENT)
        );
        assert_eq!(
            super::linux_access_path(&vfs, "/dangling", 0, 0),
            Err(errno::ENOENT)
        );
        assert_eq!(
            super::linux_access_path(&vfs, "/dangling", 0, super::ACCESS_AT_SYMLINK_NOFOLLOW),
            Ok(())
        );
        assert_eq!(super::linux_access_path(&vfs, "", 0, 0), Err(errno::ENOENT));
        assert_eq!(
            super::linux_access_path(&vfs, "/data", 8, 0),
            Err(errno::EINVAL)
        );
        assert_eq!(
            super::linux_access_path(&vfs, "/data", 0, 0x400),
            Err(errno::EINVAL)
        );
    }

    #[test_case]
    fn statfs_matches_asm_generic_64_layout() {
        assert_eq!(core::mem::size_of::<LinuxStatFs>(), 120);

        let statistics = LinuxStatFs::from_identity("ext2", 0x1122_3344_5566_7788, true);
        assert_eq!(statistics.f_type, 0xef53);
        assert_eq!(statistics.f_bsize, 4096);
        assert_eq!(statistics.f_frsize, 4096);
        assert_eq!(statistics.f_fsid, [0x5566_7788, 0x1122_3344]);
        assert_eq!(statistics.f_flags & 1, 1);
        assert!(statistics.f_blocks > statistics.f_bavail);
        assert!(statistics.f_files > statistics.f_ffree);
    }

    #[test_case]
    fn timespec_timeout_rejects_invalid_fields() {
        assert_eq!(
            linux_timespec_timeout_ns(&LinuxTimespec {
                tv_sec: -1,
                tv_nsec: 0,
            }),
            Err(errno::EINVAL)
        );
        assert_eq!(
            linux_timespec_timeout_ns(&LinuxTimespec {
                tv_sec: 0,
                tv_nsec: 1_000_000_000,
            }),
            Err(errno::EINVAL)
        );
    }

    #[test_case]
    fn timespec_timeout_saturates_far_future_values() {
        assert_eq!(
            linux_timespec_timeout_ns(&LinuxTimespec {
                tv_sec: i64::MAX,
                tv_nsec: 999_999_999,
            }),
            Ok(u64::MAX)
        );
    }

    #[test_case]
    fn proc_exe_selector_accepts_only_one_process_component() {
        assert_eq!(proc_exe_selector("/proc/self/exe"), Some("self"));
        assert_eq!(
            proc_exe_selector("/proc/thread-self/exe"),
            Some("thread-self")
        );
        assert_eq!(proc_exe_selector("/proc/42/exe"), Some("42"));
        assert_eq!(proc_exe_selector("/proc/42/fd/1"), None);
        assert_eq!(proc_exe_selector("/proc//exe"), None);
    }

    #[test_case]
    fn proc_process_directory_resolves_relative_status_open() {
        use super::{O_CLOEXEC, path_at_to_absolute, proc_directory_path, stat_from_fd};
        use crate::sched::scheduler::{get_task_by_id, register_task, reset};
        use crate::task::{Task, TaskType, clear_mock_current_task, set_mock_current_task};

        reset();
        let task = Task::new("relative-proc-open".into(), 0, TaskType::User);
        let task_id = register_task(task);
        let task = get_task_by_id(task_id).unwrap();
        let pid = task.get_namespace_id();
        let directory_path = alloc::format!("/proc/{pid}");
        let mut abi = crate::abi::linux::generic::LinuxAbi::default();
        let dirfd =
            super::super::proc_fd::open_process_directory(&mut abi, &task, &directory_path, 0)
                .unwrap();
        assert_eq!(
            proc_directory_path(&abi, &task, dirfd as i32),
            Some(directory_path.clone())
        );
        let (directory_stat, _) = stat_from_fd(&abi, &task, dirfd).unwrap();
        assert_eq!(directory_stat.st_mode & S_IFMT, S_IFDIR);

        let vfs = crate::fs::VfsManager::new();
        let status_path = path_at_to_absolute(&abi, &task, &vfs, dirfd as i32, "status").unwrap();
        assert_eq!(status_path, alloc::format!("{directory_path}/status"));
        set_mock_current_task(task.clone());
        let status_fd =
            super::super::proc_text::open_proc_text_file(&mut abi, &task, &status_path, O_CLOEXEC)
                .unwrap();
        let object = task
            .handle_table
            .get(abi.get_handle(status_fd).unwrap())
            .unwrap();
        let file = object.as_file().unwrap();
        let mut status = alloc::vec![0u8; 512];
        let read = file.read(&mut status).unwrap();
        assert!(
            core::str::from_utf8(&status[..read])
                .unwrap()
                .contains(&alloc::format!("Pid:\t{pid}\n"))
        );

        drop(object);
        let task_path = path_at_to_absolute(&abi, &task, &vfs, dirfd as i32, "task").unwrap();
        assert_eq!(task_path, alloc::format!("{directory_path}/task"));
        let task_fd =
            super::super::proc_fd::open_task_directory(&mut abi, &task, &task_path, 0).unwrap();
        let task_object = task
            .handle_table
            .get(abi.get_handle(task_fd).unwrap())
            .unwrap();
        assert_eq!(
            super::super::proc_fd::directory_path(task_object.as_file().unwrap()),
            Some(task_path.as_str())
        );
        drop(task_object);
        clear_mock_current_task();
        drop(task);
        reset();
    }

    #[test_case]
    fn proc_exe_follow_uses_owner_view_and_nofollow_keeps_link_identity() {
        use crate::sched::scheduler::{
            add_task, register_online_cpu, remove_from_ready_queues, reset,
        };
        use crate::task::{Task, TaskType};
        use alloc::sync::Arc;

        reset();
        let cpu = crate::arch::get_cpu().get_cpuid();
        register_online_cpu(cpu);
        let caller = Task::new("proc-exe-caller".into(), 1, TaskType::Kernel);
        caller.init();
        let caller_id = add_task(caller, cpu);
        remove_from_ready_queues(caller_id);
        let caller = super::get_task_by_id(caller_id).unwrap();
        let caller_vfs = Arc::new(crate::fs::VfsManager::new());
        caller_vfs.create_dir("/program").unwrap();
        *caller.vfs.write() = Some(caller_vfs);

        let owner = Task::new("proc-exe-owner".into(), 1, TaskType::Kernel);
        owner.init();
        let owner_id = add_task(owner, cpu);
        remove_from_ready_queues(owner_id);
        let owner = super::get_task_by_id(owner_id).unwrap();
        assert!(caller.adopt_registered_child(&owner));
        let owner_vfs = Arc::new(crate::fs::VfsManager::new());
        owner_vfs
            .create_file("/program", crate::fs::FileType::RegularFile)
            .unwrap();
        *owner.vfs.write() = Some(owner_vfs);
        owner.set_executable_path("/program");
        *owner.name.write() = "renamed-thread".into();

        let pid = caller.get_namespace().resolve_local_id(owner_id).unwrap();
        let selector = alloc::format!("{pid}");
        let path = alloc::format!("/proc/{pid}/exe");
        let (file, _) = super::proc_exe_stat(&caller, &path, &selector, false).unwrap();
        assert_eq!(file.st_mode & 0o170000, super::S_IFREG);
        let (link, _) = super::proc_exe_stat(&caller, &path, &selector, true).unwrap();
        assert_eq!(link.st_mode & 0o170000, super::S_IFLNK);
        assert_eq!(link.st_size, "/program".len() as i64);
        assert_eq!(link.st_ino, owner.get_thread_group_id() as u64);
        drop(owner);
        drop(caller);
        reset();
    }

    #[test_case]
    fn proc_exe_stat_describes_symlink_and_target_size() {
        let statistics = proc_exe_linux_stat(42, 31);

        assert_eq!(statistics.st_ino, 42);
        assert_eq!(statistics.st_mode & S_IFMT, S_IFLNK);
        assert_eq!(statistics.st_mode & 0o777, 0o777);
        assert_eq!(statistics.st_nlink, 1);
        assert_eq!(statistics.st_size, 31);
    }
}
