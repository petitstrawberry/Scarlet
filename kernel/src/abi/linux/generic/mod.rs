#[cfg(scheduler)]
pub mod cgroup;
#[cfg(not(scheduler))]
#[path = "cgroup_disabled.rs"]
pub mod cgroup;
pub mod credentials;
mod device_tree;
#[cfg(feature = "unikernel")]
pub mod direct;
#[cfg(feature = "unikernel")]
mod direct_signal;
#[cfg(all(feature = "unikernel", scheduler))]
pub(crate) mod direct_thread;
#[cfg(all(feature = "unikernel", not(scheduler)))]
#[path = "direct_thread_disabled.rs"]
pub(crate) mod direct_thread;
mod power_supply;
pub mod seccomp;
#[macro_use]
mod macros;
pub mod errno;
pub(crate) mod exec;
mod fd_transfer;
pub mod fs;
pub mod futex;
mod log;
mod memfd;
pub(crate) use fd_transfer::DescriptorReceipt;
mod bpf;
mod config;
mod inotify;
pub mod mm;
mod mount_namespace;
mod native_handle;
mod oom;
pub mod pipe;
mod pressure;
pub mod proc;
mod proc_fd;
mod proc_text;
mod process_memory;
pub(crate) mod quota;
mod record_lock;
pub mod signal;
mod signalfd;
#[cfg(feature = "network")]
pub mod socket;
#[cfg(not(feature = "network"))]
#[path = "socket_disabled.rs"]
pub mod socket;
#[cfg(test)]
pub(crate) mod test_support;
pub mod time;
pub mod utimens;
mod xattr;

use alloc::{collections::BTreeMap, sync::Arc, vec, vec::Vec};

use self::time::PosixTimer;
use crate::arch::Trapframe;
#[cfg(target_arch = "aarch64")]
use crate::sync::Mutex;
use crate::sync::{IrqRwSpinLock, IrqSpinLock};

const MAX_FDS: usize = 1024;
/// Maximum POSIX timers owned by one Linux process/thread group.
pub const MAX_POSIX_TIMERS: usize = 1024;

struct PosixTimerTable {
    timers: BTreeMap<u64, Arc<PosixTimer>>,
    next_timer_id: u64,
    /// The process's `ITIMER_REAL` (setitimer, and libc's alarm), made on
    /// first use. It sends SIGALRM.
    itimer_real: Option<Arc<PosixTimer>>,
}

impl PosixTimerTable {
    fn new() -> Self {
        Self {
            timers: BTreeMap::new(),
            next_timer_id: 1,
            itimer_real: None,
        }
    }

    fn reserve_id(&mut self) -> Option<u64> {
        if self.timers.len() >= MAX_POSIX_TIMERS {
            return None;
        }

        let mut id = self.next_timer_id.max(1);
        for _ in 0..MAX_POSIX_TIMERS {
            if !self.timers.contains_key(&id) {
                self.next_timer_id = id.wrapping_add(1).max(1);
                return Some(id);
            }
            id = id.wrapping_add(1).max(1);
        }
        None
    }
}

impl Drop for PosixTimerTable {
    fn drop(&mut self) {
        for timer in self.timers.values().chain(self.itimer_real.iter()) {
            timer.cancel();
        }
    }
}

#[derive(Clone, Default)]
pub struct LinuxThreadState {
    pub parent_tid_ptr: Option<usize>,
    pub child_tid_ptr: Option<usize>,
    pub clear_child_tid_ptr: Option<usize>,
    pub robust_list_head: Option<usize>,
    pub robust_list_len: usize,
    pub tls_pointer: Option<usize>,
    pub sigaltstack_sp: usize,
    pub sigaltstack_size: usize,
    pub sigaltstack_flags: u32,
    /// Linux-visible, namespace-local thread-group ID.
    ///
    /// Kernel task relationships use global task IDs. Keeping the ABI-facing
    /// TGID in the namespace domain prevents `getpid`, `SO_PEERCRED`, and
    /// `/proc/<pid>` from describing the same process with different numbers.
    pub tgid: usize,
    pub pending_clone_is_thread: bool,
    pub pending_clone_share_sighand: bool,
}

#[derive(Clone)]
pub struct LinuxFdTable {
    fd_to_handle: Vec<Option<u32>>,
    fd_flags: Vec<u32>,
    file_status_flags: Vec<u32>,
    free_fds: Vec<usize>,
    generations: Vec<u64>,
    epolls: BTreeMap<u32, Arc<fs::EpollLifetime>>,
}

impl Default for LinuxFdTable {
    fn default() -> Self {
        let mut free_fds: Vec<usize> = (0..MAX_FDS).collect();
        free_fds.reverse();

        Self {
            fd_to_handle: vec![None; MAX_FDS],
            generations: vec![0; MAX_FDS],
            fd_flags: vec![0; MAX_FDS],
            file_status_flags: vec![0; MAX_FDS],
            free_fds,
            epolls: BTreeMap::new(),
        }
    }
}

impl LinuxFdTable {
    /// Make a closed number available again. The free list descends, so its
    /// last entry is the lowest number, which Linux always hands out first.
    fn release_number(&mut self, fd: usize) {
        let position = self.free_fds.partition_point(|&free| free > fd);
        self.free_fds.insert(position, fd);
    }

    fn retain_epoll(&mut self, handle: u32) {
        if fs::is_epoll_handle(handle) {
            self.epolls
                .entry(handle)
                .or_insert_with(|| Arc::new(fs::EpollLifetime::new(handle)));
        }
    }
    fn prune_epolls(&mut self) {
        let descriptors = &self.fd_to_handle;
        self.epolls
            .retain(|handle, _| descriptors.contains(&Some(*handle)));
    }
}

#[derive(Clone)]
pub struct LinuxAbi {
    pub(super) extensions: &'static dyn super::extensions::LinuxAbiExtensions,
    pub namespace: Arc<crate::task::namespace::TaskNamespace>,
    fd_table: Arc<IrqRwSpinLock<LinuxFdTable>>,
    pub signal_state: Arc<IrqSpinLock<signal::SignalState>>,
    pub thread_state: LinuxThreadState,
    posix_timers: Arc<IrqSpinLock<PosixTimerTable>>,
    record_locks: Arc<record_lock::ProcessLocks>,
    exec_unlocks: Vec<record_lock::FileKey>,
    pub(crate) umask: u32,
    pub(crate) keep_caps: bool,
    pub(crate) keep_caps_locked: bool,
    #[cfg(target_arch = "aarch64")]
    pub(crate) signal_restorer: Arc<Mutex<Option<usize>>>,
}

impl Default for LinuxAbi {
    fn default() -> Self {
        let namespace = crate::task::namespace::get_root_namespace().clone();

        Self {
            extensions: &super::extensions::NoExtensions,
            namespace,
            fd_table: Arc::new(IrqRwSpinLock::new(LinuxFdTable::default())),
            signal_state: Arc::new(IrqSpinLock::new(signal::SignalState::new())),
            thread_state: LinuxThreadState::default(),
            posix_timers: Arc::new(IrqSpinLock::new(PosixTimerTable::new())),
            record_locks: Arc::new(record_lock::ProcessLocks::new()),
            exec_unlocks: Vec::new(),
            umask: 0o022,
            keep_caps: false,
            keep_caps_locked: false,
            #[cfg(target_arch = "aarch64")]
            signal_restorer: Arc::new(Mutex::new(None)),
        }
    }
}

impl LinuxAbi {
    /// Compose the common Linux implementation with an ABI-specific policy.
    /// Exec copies descriptor state separately, so extensions never migrate
    /// from the source process into a plain Linux target ABI.
    pub fn with_extensions(extensions: &'static dyn super::extensions::LinuxAbiExtensions) -> Self {
        Self {
            extensions,
            ..Self::default()
        }
    }

    pub(crate) fn bind_task_signals(&self, task: &crate::task::Task) {
        *task.linux_signal_state.lock() = Some(Arc::downgrade(&self.signal_state));
    }

    /// The state of a new thread of a linked application: everything but the
    /// signal mask and the thread's own futex pointers is shared.
    #[cfg(all(feature = "unikernel", scheduler))]
    pub(crate) fn for_application_thread(
        &self,
        parent: &crate::task::Task,
        child: &crate::task::Task,
    ) -> Self {
        let mut abi = self.clone();
        abi.clone_signal_state_with_group(true, true);
        abi.bind_task_signals(child);
        if abi.thread_state.tgid == 0 {
            abi.thread_state.tgid = parent.get_namespace_id();
        }
        abi.thread_state.robust_list_head = None;
        abi.thread_state.clear_child_tid_ptr = None;
        abi
    }

    pub(crate) fn fork_signal_state(&mut self) {
        self.clone_signal_state(false);
    }

    pub(crate) fn clone_signal_state(&mut self, share_handlers: bool) {
        self.clone_signal_state_with_group(share_handlers, false);
    }

    pub(crate) fn clone_signal_state_with_group(
        &mut self,
        share_handlers: bool,
        share_pending: bool,
    ) {
        // Each child owns its mask and thread-directed queue. Only threads
        // share process-directed pending records; CLONE_SIGHAND alone shares
        // the disposition table without joining that process queue.
        let state = self
            .signal_state
            .lock()
            .clone_for_child(share_handlers, share_pending);
        self.signal_state = Arc::new(IrqSpinLock::new(state));
        #[cfg(target_arch = "aarch64")]
        {
            let restorer = *self.signal_restorer.lock();
            self.signal_restorer = Arc::new(Mutex::new(restorer));
        }
    }

    /// Prepare an independent fd table without closing any handle in the caller.
    pub fn prepare_exec_fds(&mut self, source: Option<&Self>, image: &crate::task::Task) {
        credentials::prepare_exec(image);
        self.keep_caps = false;
        if let Some(source) = source {
            self.keep_caps_locked = source.keep_caps_locked;
            self.umask = source.umask;
            self.record_locks = source.record_locks.clone();
            let mut signals = source.signal_state.lock().clone();
            signals.reset_caught_handlers();
            self.signal_state = Arc::new(IrqSpinLock::new(signals));
        }
        let mut table = source
            .map(|old| old.fd_table.read().clone())
            .unwrap_or_default();
        if source.is_none() {
            for handle in image.handle_table.active_handles() {
                if (handle as usize) < MAX_FDS {
                    table.generations[handle as usize] = 1;
                    table.fd_to_handle[handle as usize] = Some(handle);
                    if image
                        .handle_table
                        .get_metadata(handle)
                        .is_some_and(|metadata| {
                            matches!(
                                metadata.special_semantics,
                                Some(crate::object::handle::SpecialSemantics::CloseOnExec)
                            )
                        })
                    {
                        // An explicit mapping retains this descriptor now, but
                        // its flag still applies to the next ordinary exec.
                        table.fd_flags[handle as usize] = fs::FD_CLOEXEC;
                    }
                }
            }
        }
        for fd in 0..MAX_FDS {
            if let Some(handle) = table.fd_to_handle[fd] {
                if (source.is_some() && table.fd_flags[fd] & fs::FD_CLOEXEC != 0)
                    || (!fs::is_epoll_handle(handle) && !image.handle_table.is_valid_handle(handle))
                {
                    // Defer lock release until exec commits. A failed loader
                    // must preserve both the descriptor and its POSIX locks.
                    if source.is_some() {
                        if let Some(key) = crate::task::mytask()
                            .and_then(|task| task.handle_table.get(handle))
                            .and_then(|object| record_lock::file_key(&object))
                        {
                            self.exec_unlocks.push(key);
                        }
                    }
                    drop(image.handle_table.remove(handle));
                    table.fd_to_handle[fd] = None;
                    table.fd_flags[fd] = 0;
                    table.file_status_flags[fd] = 0;
                }
            }
        }
        table.free_fds = (0..MAX_FDS)
            .rev()
            .filter(|&fd| table.fd_to_handle[fd].is_none())
            .collect();
        table.prune_epolls();
        self.fd_table = Arc::new(IrqRwSpinLock::new(table));
        self.namespace = image.get_namespace().clone();
        self.thread_state.tgid = image.try_get_namespace_id().unwrap_or(0);
    }
    pub fn thread_state(&self) -> &LinuxThreadState {
        &self.thread_state
    }

    pub fn reset_record_locks(&mut self) {
        self.record_locks = Arc::new(record_lock::ProcessLocks::new());
        self.exec_unlocks.clear();
    }

    pub fn clear_record_locks(&self) {
        self.record_locks.unlock_all();
    }

    pub fn commit_exec_record_locks(&mut self) {
        for key in self.exec_unlocks.drain(..) {
            self.record_locks.unlock_file(key);
        }
    }

    pub(crate) fn release_record_locks_for_object(&self, object: &crate::object::KernelObject) {
        if let Some(key) = record_lock::file_key(object) {
            self.record_locks.unlock_file(key);
        }
    }
    pub(crate) fn close_descriptor_object(
        &self,
        task: &crate::task::Task,
        object: &crate::object::KernelObject,
    ) {
        self.release_record_locks_for_object(object);
        self.extensions.flush_on_close(task, object);
    }

    pub fn thread_state_mut(&mut self) -> &mut LinuxThreadState {
        &mut self.thread_state
    }

    /// Return the Linux-visible thread-group ID for a task.
    ///
    /// A newly forked process cannot store its own TGID until it has been
    /// registered and assigned a namespace-local ID, so zero means to use the
    /// task's namespace ID. Threads inherit the leader's stored TGID.
    ///
    /// # Arguments
    ///
    /// * `task` - Task whose process ID should be exposed to Linux userspace.
    ///
    /// # Returns
    ///
    /// The namespace-local Linux process ID.
    pub(crate) fn visible_thread_group_id(&self, task: &crate::task::Task) -> usize {
        if self.thread_state.tgid != 0 {
            self.thread_state.tgid
        } else {
            task.get_namespace_id()
        }
    }

    pub fn unshare_fd_table(&mut self) {
        let snapshot = self.fd_table.read().clone();
        self.fd_table = Arc::new(IrqRwSpinLock::new(snapshot));
    }

    pub fn allocate_fd(&mut self, handle: u32) -> Result<usize, &'static str> {
        let mut table = self.fd_table.write();
        let fd = *table.free_fds.last().ok_or("Too many open files")?;
        let generation = table.generations[fd]
            .checked_add(1)
            .ok_or("Descriptor generation exhausted")?;
        table.free_fds.pop();
        table.generations[fd] = generation;
        table.fd_to_handle[fd] = Some(handle);
        table.retain_epoll(handle);
        Ok(fd)
    }

    pub fn allocate_specific_fd(&mut self, fd: usize, handle: u32) -> Result<(), &'static str> {
        if fd >= MAX_FDS {
            return Err("File descriptor out of range");
        }
        let mut table = self.fd_table.write();
        if table.fd_to_handle[fd].is_some() {
            return Err("File descriptor already in use");
        }
        let generation = table.generations[fd]
            .checked_add(1)
            .ok_or("Descriptor generation exhausted")?;
        if let Some(pos) = table.free_fds.iter().position(|&x| x == fd) {
            table.free_fds.remove(pos);
        }
        table.generations[fd] = generation;
        table.fd_to_handle[fd] = Some(handle);
        table.retain_epoll(handle);
        Ok(())
    }

    pub fn get_handle(&self, fd: usize) -> Option<u32> {
        if fd < MAX_FDS {
            self.fd_table.read().fd_to_handle[fd]
        } else {
            None
        }
    }

    pub fn remove_fd(&mut self, fd: usize) -> Option<u32> {
        if fd < MAX_FDS {
            let mut table = self.fd_table.write();
            if let Some(handle) = table.fd_to_handle[fd].take() {
                table.fd_flags[fd] = 0;
                table.file_status_flags[fd] = 0;
                table.release_number(fd);
                table.prune_epolls();
                Some(handle)
            } else {
                None
            }
        } else {
            None
        }
    }

    pub fn find_fd_by_handle(&self, handle: u32) -> Option<usize> {
        let table = self.fd_table.read();
        for (fd, &mapped_handle) in table.fd_to_handle.iter().enumerate() {
            if let Some(h) = mapped_handle {
                if h == handle {
                    return Some(fd);
                }
            }
        }
        None
    }

    pub fn init_std_fds(&mut self, stdin_handle: u32, stdout_handle: u32, stderr_handle: u32) {
        let mut table = self.fd_table.write();
        for fd in 0..3 {
            table.generations[fd] = table.generations[fd]
                .checked_add(1)
                .expect("stdio descriptor generation exhausted");
        }
        table.fd_to_handle[0] = Some(stdin_handle);
        table.fd_to_handle[1] = Some(stdout_handle);
        table.fd_to_handle[2] = Some(stderr_handle);
        table.free_fds.retain(|&fd| fd != 0 && fd != 1 && fd != 2);
    }

    pub fn get_fd_flags(&self, fd: usize) -> Option<u32> {
        let table = self.fd_table.read();
        if fd < MAX_FDS && table.fd_to_handle[fd].is_some() {
            Some(table.fd_flags[fd])
        } else {
            None
        }
    }

    pub fn set_fd_flags(&mut self, fd: usize, flags: u32) -> Result<(), &'static str> {
        use crate::{object::handle::SpecialSemantics, task::mytask};

        let handle = {
            let mut table = self.fd_table.write();
            if fd >= MAX_FDS || table.fd_to_handle[fd].is_none() {
                return Err("Invalid file descriptor");
            }
            let handle = table.fd_to_handle[fd].unwrap();
            table.fd_flags[fd] = flags;
            handle
        };

        if let Some(task) = mytask() {
            if let Some(current_metadata) = task.handle_table.get_metadata(handle) {
                let mut new_metadata = current_metadata.clone();

                if flags & fs::FD_CLOEXEC != 0 {
                    new_metadata.special_semantics = Some(SpecialSemantics::CloseOnExec);
                } else {
                    if matches!(
                        new_metadata.special_semantics,
                        Some(SpecialSemantics::CloseOnExec)
                    ) {
                        new_metadata.special_semantics = None;
                    }
                }

                let _ = task.handle_table.update_metadata(handle, new_metadata);
            }
        }

        Ok(())
    }

    /// The handle of a descriptor that can access its file. An `O_PATH`
    /// descriptor only names one: Linux answers `EBADF` for its contents.
    pub fn get_data_handle(&self, fd: usize) -> Option<u32> {
        self.get_handle(fd).filter(|_| {
            self.get_file_status_flags(fd)
                .is_none_or(|flags| flags & fs::O_PATH as u32 == 0)
        })
    }

    pub fn get_file_status_flags(&self, fd: usize) -> Option<u32> {
        let table = self.fd_table.read();
        if fd < MAX_FDS && table.fd_to_handle[fd].is_some() {
            Some(table.file_status_flags[fd])
        } else {
            None
        }
    }

    pub fn set_file_status_flags(&mut self, fd: usize, flags: u32) -> Result<(), &'static str> {
        let mut table = self.fd_table.write();
        if fd < MAX_FDS && table.fd_to_handle[fd].is_some() {
            table.file_status_flags[fd] = flags;
            Ok(())
        } else {
            Err("Invalid file descriptor")
        }
    }

    pub fn fd_count(&self) -> usize {
        self.fd_table
            .read()
            .fd_to_handle
            .iter()
            .filter(|&&h| h.is_some())
            .count()
    }

    pub fn allocated_fds(&self) -> Vec<usize> {
        self.fd_table
            .read()
            .fd_to_handle
            .iter()
            .enumerate()
            .filter_map(|(fd, &handle)| if handle.is_some() { Some(fd) } else { None })
            .collect()
    }

    pub fn process_signals(&self, trapframe: &mut Trapframe) -> bool {
        let mut signal_state = self.signal_state.lock();
        signal::process_pending_signals_with_state(&mut *signal_state, trapframe)
    }

    pub fn handle_event_direct(&self, event: &crate::ipc::event::Event) {
        if signal::is_pending_wake(event) {
            return;
        }
        if let Some(signal) = signal::handle_event_to_signal(event) {
            let mut signal_state = self.signal_state.lock();
            signal_state.add_pending(signal);
        }
    }

    pub fn has_pending_signals(&self) -> bool {
        let signal_state = self.signal_state.lock();
        signal_state.next_deliverable_signal().is_some()
    }

    pub fn create_posix_timer<F>(&self, create: F) -> Result<u64, ()>
    where
        F: FnOnce(u64) -> Arc<PosixTimer>,
    {
        let mut table = self.posix_timers.lock();
        let id = table.reserve_id().ok_or(())?;
        table.timers.insert(id, create(id));
        Ok(id)
    }

    pub fn get_posix_timer(&self, id: u64) -> Option<Arc<PosixTimer>> {
        self.posix_timers.lock().timers.get(&id).cloned()
    }

    /// The process's `ITIMER_REAL`, which sends SIGALRM.
    pub fn itimer_real(&self, owner_task_id: usize) -> Arc<PosixTimer> {
        let mut table = self.posix_timers.lock();
        table
            .itimer_real
            .get_or_insert_with(|| {
                Arc::new(PosixTimer::new(
                    0,
                    time::CLOCK_MONOTONIC,
                    time::SIGEV_SIGNAL,
                    signal::LinuxSignal::SIGALRM as i32,
                    0,
                    owner_task_id,
                    self.signal_state.clone(),
                ))
            })
            .clone()
    }

    pub fn remove_posix_timer(&self, id: u64) -> Option<Arc<PosixTimer>> {
        self.posix_timers.lock().timers.remove(&id)
    }

    pub fn reset_posix_timers(&mut self) {
        self.posix_timers = Arc::new(IrqSpinLock::new(PosixTimerTable::new()));
    }

    /// Release this ABI instance's reference to its process-shared timer table.
    ///
    /// A thread exit must not cancel timers still shared by sibling threads; the
    /// final reference releases the table and its Drop implementation cancels any
    /// remaining timers.
    pub fn release_posix_timers_on_task_exit(&mut self) {
        self.reset_posix_timers();
    }

    /// Cancel all timers in the process-shared timer table.
    ///
    /// This is idempotent and is used by exit_group before sibling tasks retain
    /// the shared table through their zombie lifetime.
    pub fn cancel_posix_timers_on_process_exit(&self) {
        let table = self.posix_timers.lock();
        for timer in table.timers.values().chain(table.itimer_real.iter()) {
            timer.cancel();
        }
    }
}

/// Linux libc probes newer syscalls and falls back only on ENOSYS.
pub(crate) fn unsupported_syscall(trapframe: &mut Trapframe) -> usize {
    if let Some(task) = crate::task::mytask() {
        trapframe.increment_pc_next(&task);
    }
    errno::to_result(errno::ENOSYS)
}

pub fn dispatch_common_syscall(
    abi: &mut LinuxAbi,
    frame: &mut crate::arch::Trapframe,
    number: usize,
) -> Option<usize> {
    if number == scarlet_abi::LINUX_DUP_NATIVE_HANDLE {
        Some(native_handle::duplicate(abi, frame))
    } else {
        dispatch_standard_common_syscall(abi, frame, number)
    }
}

syscall_table! {
    dispatch_standard_common_syscall,
    Invalid = 0 => |_abi: &mut crate::abi::linux::generic::LinuxAbi, _trapframe: &mut crate::arch::Trapframe| {
        0
    },
    Setxattr = 5 => xattr::sys_setxattr,
    Lsetxattr = 6 => xattr::sys_lsetxattr,
    Fsetxattr = 7 => xattr::sys_fsetxattr,
    Getxattr = 8 => xattr::sys_getxattr,
    Lgetxattr = 9 => xattr::sys_lgetxattr,
    Fgetxattr = 10 => xattr::sys_fgetxattr,
    Listxattr = 11 => xattr::sys_listxattr,
    Llistxattr = 12 => xattr::sys_llistxattr,
    Flistxattr = 13 => xattr::sys_flistxattr,
    Removexattr = 14 => xattr::sys_removexattr,
    Lremovexattr = 15 => xattr::sys_lremovexattr,
    Fremovexattr = 16 => xattr::sys_fremovexattr,
    Getcwd = 17 => fs::sys_getcwd,
    Eventfd2 = 19 => fs::sys_eventfd2,
    EpollCtl = 21 => fs::sys_epoll_ctl,
    EpollPwait = 22 => fs::sys_epoll_pwait,
    EpollCreate1 = 20 => fs::sys_epoll_create1,
    Flock = 32 => fs::sys_flock,
    Dup = 23 => fs::sys_dup,
    Dup3 = 24 => fs::sys_dup3,
    Fcntl = 25 => fs::sys_fcntl,
    InotifyInit1 = 26 => inotify::sys_init1,
    InotifyAddWatch = 27 => inotify::sys_add_watch,
    InotifyRmWatch = 28 => inotify::sys_rm_watch,
    Ioctl = 29 => fs::sys_ioctl,
    MknodAt = 33 => fs::sys_mknodat,
    MkdirAt = 34 => fs::sys_mkdirat,
    UnlinkAt = 35 => fs::sys_unlinkat,
    SymlinkAt = 36 => fs::sys_symlinkat,
    RenameAt = 38 => fs::sys_renameat,
    Umount2 = 39 => fs::sys_umount2,
    Mount = 40 => fs::sys_mount,
    Statfs = 43 => fs::sys_statfs,
    Fstatfs = 44 => fs::sys_fstatfs,
    Ftruncate = 46 => fs::sys_ftruncate,
    Fallocate = 47 => fs::sys_fallocate,
    LinkAt = 37 => fs::sys_linkat,
    FaccessAt = 48 => fs::sys_faccessat,
    Chdir = 49 => fs::sys_chdir,
    Fchdir = 50 => fs::sys_fchdir,
    Fchmod = 52 => fs::sys_fchmod,
    FchmodAt = 53 => fs::sys_fchmodat,
    FchownAt = 54 => fs::sys_fchownat,
    Fchown = 55 => fs::sys_fchown,
    OpenAt = 56 => fs::sys_openat,
    Close = 57 => fs::sys_close,
    Pipe2 = 59 => pipe::sys_pipe2,
    GetDents64 = 61 => fs::sys_getdents64,
    Lseek = 62 => fs::sys_lseek,
    Read = 63 => fs::sys_read,
    Write = 64 => fs::sys_write,
    Readv = 65 => fs::sys_readv,
    Writev = 66 => fs::sys_writev,
    Pread64 = 67 => fs::sys_pread64,
    Pwrite64 = 68 => fs::sys_pwrite64,
    Preadv = 69 => fs::sys_preadv,
    Pwritev = 70 => fs::sys_pwritev,
    Sendfile = 71 => fs::sys_sendfile,
    Pselect6 = 72 => fs::sys_pselect6,
    Ppoll = 73 => fs::sys_ppoll,
    Signalfd4 = 74 => signalfd::sys_signalfd4,
    NewFstAtAt = 79 => fs::sys_newfstatat,
    NewFstat = 80 => fs::sys_newfstat,
    ReadLinkAt = 78 => fs::sys_readlinkat,
    Fsync = 82 => fs::sys_fsync,
    Fdatasync = 83 => fs::sys_fsync,
    UtimensAt = 88 => utimens::sys_utimensat,
    Capget = 90 => credentials::sys_capget,
    Capset = 91 => credentials::sys_capset,
    TimerfdCreate = 85 => time::sys_timerfd_create,
    TimerfdSettime = 86 => time::sys_timerfd_settime,
    TimerfdGettime = 87 => time::sys_timerfd_gettime,
    Exit = 93 => proc::sys_exit,
    ExitGroup = 94 => proc::sys_exit_group,
    SetTidAddress = 96 => proc::sys_set_tid_address,
    Waitid = 95 => proc::sys_waitid,
    Setns = 268 => mount_namespace::sys_setns,
    Unshare = 97 => proc::sys_unshare,
    Futex = 98 => futex::sys_futex,
    SetRobustList = 99 => proc::sys_set_robust_list,
    Nanosleep = 101 => time::sys_nanosleep,
    Getitimer = 102 => time::sys_getitimer,
    Setitimer = 103 => time::sys_setitimer,
    TimerCreate = 107 => time::sys_timer_create,
    TimerGettime = 108 => time::sys_timer_gettime,
    TimerGetoverrun = 109 => time::sys_timer_getoverrun,
    TimerSettime = 110 => time::sys_timer_settime,
    TimerDelete = 111 => time::sys_timer_delete,
    ClockGettime = 113 => time::sys_clock_gettime,
    ClockGetres = 114 => time::sys_clock_getres,
    ClockNanosleep = 115 => time::sys_clock_nanosleep,
    Syslog = 116 => log::sys_syslog,
    SchedSetparam = 118 => proc::sys_sched_setparam,
    SchedSetscheduler = 119 => proc::sys_sched_setscheduler,
    SchedGetscheduler = 120 => proc::sys_sched_getscheduler,
    SchedGetparam = 121 => proc::sys_sched_getparam,
    SchedSetaffinity = 122 => proc::sys_sched_setaffinity,
    SchedGetaffinity = 123 => proc::sys_sched_getaffinity,
    SchedYield = 124 => proc::sys_sched_yield,
    SchedGetPriorityMax = 125 => proc::sys_sched_get_priority_max,
    SchedGetPriorityMin = 126 => proc::sys_sched_get_priority_min,
    Sigaltstack = 132 => signal::sys_sigaltstack,
    RtSigaction = 134 => signal::sys_rt_sigaction,
    RtSigprocmask = 135 => signal::sys_rt_sigprocmask,
    RtSigtimedwait = 137 => signal::sys_rt_sigtimedwait,
    RtSigqueueinfo = 138 => signal::sys_rt_sigqueueinfo,
    Setpriority = 140 => proc::sys_setpriority,
    Getpriority = 141 => proc::sys_getpriority,
    SetRegid = 143 => credentials::sys_setregid,
    SetGid = 144 => credentials::sys_setgid,
    SetReuid = 145 => credentials::sys_setreuid,
    SetUid = 146 => credentials::sys_setuid,
    SetResUid = 147 => credentials::sys_setresuid,
    GetResUid = 148 => credentials::sys_getresuid,
    SetResGid = 149 => credentials::sys_setresgid,
    GetResGid = 150 => credentials::sys_getresgid,
    SetPgid = 154 => proc::sys_setpgid,
    GetPgid = 155 => proc::sys_getpgid,
    GetSid = 156 => proc::sys_getsid,
    SetSid = 157 => proc::sys_setsid,
    Uname = 160 => proc::sys_uname,
    Getrlimit = 163 => proc::sys_getrlimit,
    Getrusage = 165 => proc::sys_getrusage,
    Umask = 166 => fs::sys_umask,
    GetGroups = 158 => credentials::sys_getgroups,
    SetGroups = 159 => credentials::sys_setgroups,
    Prctl = 167 => proc::sys_prctl,
    Seccomp = 277 => seccomp::sys_seccomp,
    Getcpu = 168 => proc::sys_getcpu,
    Gettimeofday = 169 => time::sys_gettimeofday,
    GetPid = 172 => proc::sys_getpid,
    GetPpid = 173 => proc::sys_getppid,
    GetUid = 174 => credentials::sys_getuid,
    GetEuid = 175 => credentials::sys_geteuid,
    GetGid = 176 => credentials::sys_getgid,
    GetEgid = 177 => credentials::sys_getegid,
    GetTid = 178 => proc::sys_gettid,
    Sysinfo = 179 => proc::sys_sysinfo,
    Kill = 129 => proc::sys_kill,
    Tkill = 130 => signal::sys_tkill,
    Tgkill = 131 => signal::sys_tgkill,
    Brk = 214 => proc::sys_brk,
    Munmap = 215 => mm::sys_munmap,
    Mremap = 216 => mm::sys_mremap,
    Fadvise64 = 223 => fs::sys_fadvise64,
    Clone = 220 => proc::sys_clone,
    Execve = 221 => fs::sys_execve,
    Mmap = 222 => mm::sys_mmap,
    Mprotect = 226 => mm::sys_mprotect,
    Msync = 227 => mm::sys_msync,
    Mlock = 228 => mm::sys_mlock,
    Munlock = 229 => mm::sys_munlock,
    Mlockall = 230 => mm::sys_mlockall,
    Munlockall = 231 => mm::sys_munlockall,
    Mincore = 232 => mm::sys_mincore,
    Madvise = 233 => mm::sys_madvise,
    ProcessVmReadv = 270 => process_memory::sys_readv,
    Bpf = 280 => bpf::sys_bpf,
    Mlock2 = 284 => mm::sys_mlock2,
    Accept4 = 242 => socket::sys_accept4,
    Getrandom = 278 => fs::sys_getrandom,
    MemfdCreate = 279 => proc::sys_memfd_create,
    PidfdOpen = 434 => proc::sys_pidfd_open,
    Wait4 = 260 => proc::sys_wait4,
    Prlimit64 = 261 => proc::sys_prlimit64,
    Socket = 198 => socket::sys_socket,
    Socketpair = 199 => socket::sys_socketpair,
    Bind = 200 => socket::sys_bind,
    Listen = 201 => socket::sys_listen,
    Accept = 202 => socket::sys_accept,
    Connect = 203 => socket::sys_connect,
    GetSockname = 204 => socket::sys_getsockname,
    GetPeerName = 205 => socket::sys_getpeername,
    Sendto = 206 => socket::sys_sendto,
    Recvfrom = 207 => socket::sys_recvfrom,
    SetSockopt = 208 => socket::sys_setsockopt,
    GetSockopt = 209 => socket::sys_getsockopt,
    Shutdown = 210 => socket::sys_shutdown,
    Sendmsg = 211 => socket::sys_sendmsg,
    Sendmmsg = 269 => socket::sys_sendmmsg,
    Recvmsg = 212 => socket::sys_recvmsg,
    Statx = 291 => fs::sys_statx,
    RenameAt2 = 276 => fs::sys_renameat2,
    Membarrier = 283 => proc::sys_membarrier,
    FaccessAt2 = 439 => fs::sys_faccessat2,
    ;
    direct {
        ClockGettime => clock_gettime = scarlet_unikernel_linux_clock_gettime {
            clock_id: i32 = 0,
            timespec: usize = 1,
        } -> isize = crate::abi::linux::generic::direct::invoke(|_abi, task| {
            crate::abi::linux::generic::time::clock_gettime_args(task, clock_id, timespec)
        });

        RtSigprocmask => rt_sigprocmask = scarlet_unikernel_linux_rt_sigprocmask {
            how: usize = 0,
            set: usize = 1,
            oldset: usize = 2,
            sigsetsize: usize = 3,
        } -> isize = crate::abi::linux::generic::direct_signal::rt_sigprocmask(how, set, oldset, sigsetsize);

        Kill => kill = scarlet_unikernel_linux_kill {
            pid: i32 = 0,
            signal: i32 = 1,
        } -> isize = crate::abi::linux::generic::direct_signal::kill(pid, signal);

        Tkill => tkill = scarlet_unikernel_linux_tkill {
            tid: i32 = 0,
            signal: i32 = 1,
        } -> isize = crate::abi::linux::generic::direct_signal::tkill(tid, signal);

        Tgkill => tgkill = scarlet_unikernel_linux_tgkill {
            tgid: i32 = 0,
            tid: i32 = 1,
            signal: i32 = 2,
        } -> isize = crate::abi::linux::generic::direct_signal::tgkill(tgid, tid, signal);

        Exit => exit = scarlet_unikernel_linux_exit {
            status: i32 = 0,
        } -> ! = crate::abi::linux::generic::direct::exit_with(status);

        ExitGroup => exit_group = scarlet_unikernel_linux_exit_group {
            status: i32 = 0,
        } -> ! = crate::abi::linux::generic::direct::exit_with_group(status, "exit_group");
    }
    ;
    synthetic {
        Read => read = scarlet_unikernel_linux_read {
            fd: usize = 0,
            buffer: usize = 1,
            count: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_read;

        Write => write = scarlet_unikernel_linux_write {
            fd: usize = 0,
            buffer: usize = 1,
            count: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_write;

        Nanosleep => nanosleep = scarlet_unikernel_linux_nanosleep {
            requested: usize = 0,
            remaining: usize = 1,
        } -> isize = crate::abi::linux::generic::time::sys_nanosleep;

        ClockNanosleep => clock_nanosleep = scarlet_unikernel_linux_clock_nanosleep {
            clock_id: usize = 0,
            flags: usize = 1,
            requested: usize = 2,
            remaining: usize = 3,
        } -> isize = crate::abi::linux::generic::time::sys_clock_nanosleep;

        Futex => futex = scarlet_unikernel_linux_futex {
            uaddr: usize = 0,
            op: usize = 1,
            value: usize = 2,
            timeout: usize = 3,
            uaddr2: usize = 4,
            value3: usize = 5,
        } -> isize = crate::abi::linux::generic::futex::sys_futex;

        SchedYield => sched_yield = scarlet_unikernel_linux_sched_yield {
        } -> isize = crate::abi::linux::generic::proc::sys_sched_yield;

        Ppoll => ppoll = scarlet_unikernel_linux_ppoll {
            fds: usize = 0,
            nfds: usize = 1,
            timeout: usize = 2,
            sigmask: usize = 3,
            sigsetsize: usize = 4,
        } -> isize = crate::abi::linux::generic::fs::sys_ppoll;

        Pselect6 => pselect6 = scarlet_unikernel_linux_pselect6 {
            nfds: usize = 0,
            readfds: usize = 1,
            writefds: usize = 2,
            exceptfds: usize = 3,
            timeout: usize = 4,
            sigmask: usize = 5,
        } -> isize = crate::abi::linux::generic::fs::sys_pselect6;

        Eventfd2 => eventfd2 = scarlet_unikernel_linux_eventfd2 {
            initval: usize = 0,
            flags: usize = 1,
        } -> isize = crate::abi::linux::generic::fs::sys_eventfd2;

        EpollCreate1 => epoll_create1 = scarlet_unikernel_linux_epoll_create1 {
            flags: usize = 0,
        } -> isize = crate::abi::linux::generic::fs::sys_epoll_create1;

        EpollCtl => epoll_ctl = scarlet_unikernel_linux_epoll_ctl {
            epfd: usize = 0,
            op: usize = 1,
            fd: usize = 2,
            event: usize = 3,
        } -> isize = crate::abi::linux::generic::fs::sys_epoll_ctl;

        EpollPwait => epoll_pwait = scarlet_unikernel_linux_epoll_pwait {
            epfd: usize = 0,
            events: usize = 1,
            maxevents: usize = 2,
            timeout: usize = 3,
            sigmask: usize = 4,
            sigsetsize: usize = 5,
        } -> isize = crate::abi::linux::generic::fs::sys_epoll_pwait;

        TimerfdCreate => timerfd_create = scarlet_unikernel_linux_timerfd_create {
            clock_id: usize = 0,
            flags: usize = 1,
        } -> isize = crate::abi::linux::generic::time::sys_timerfd_create;

        TimerfdSettime => timerfd_settime = scarlet_unikernel_linux_timerfd_settime {
            fd: usize = 0,
            flags: usize = 1,
            new_value: usize = 2,
            old_value: usize = 3,
        } -> isize = crate::abi::linux::generic::time::sys_timerfd_settime;

        TimerfdGettime => timerfd_gettime = scarlet_unikernel_linux_timerfd_gettime {
            fd: usize = 0,
            current: usize = 1,
        } -> isize = crate::abi::linux::generic::time::sys_timerfd_gettime;

        Brk => brk = scarlet_unikernel_linux_brk {
            addr: usize = 0,
        } -> isize = crate::abi::linux::generic::proc::sys_brk;

        Mmap => mmap = scarlet_unikernel_linux_mmap {
            addr: usize = 0,
            length: usize = 1,
            prot: usize = 2,
            flags: usize = 3,
            fd: usize = 4,
            offset: usize = 5,
        } -> isize = crate::abi::linux::generic::mm::sys_mmap;

        Munmap => munmap = scarlet_unikernel_linux_munmap {
            addr: usize = 0,
            length: usize = 1,
        } -> isize = crate::abi::linux::generic::mm::sys_munmap;

        Mprotect => mprotect = scarlet_unikernel_linux_mprotect {
            addr: usize = 0,
            length: usize = 1,
            prot: usize = 2,
        } -> isize = crate::abi::linux::generic::mm::sys_mprotect;

        Madvise => madvise = scarlet_unikernel_linux_madvise {
            addr: usize = 0,
            length: usize = 1,
            advice: usize = 2,
        } -> isize = crate::abi::linux::generic::mm::sys_madvise;

        Mremap => mremap = scarlet_unikernel_linux_mremap {
            old_address: usize = 0,
            old_size: usize = 1,
            new_size: usize = 2,
            flags: usize = 3,
            new_address: usize = 4,
        } -> isize = crate::abi::linux::generic::mm::sys_mremap;

        Msync => msync = scarlet_unikernel_linux_msync {
            addr: usize = 0,
            length: usize = 1,
            flags: usize = 2,
        } -> isize = crate::abi::linux::generic::mm::sys_msync;

        Mlock => mlock = scarlet_unikernel_linux_mlock {
            addr: usize = 0,
            length: usize = 1,
        } -> isize = crate::abi::linux::generic::mm::sys_mlock;

        Munlock => munlock = scarlet_unikernel_linux_munlock {
            addr: usize = 0,
            length: usize = 1,
        } -> isize = crate::abi::linux::generic::mm::sys_munlock;

        Mlockall => mlockall = scarlet_unikernel_linux_mlockall {
            flags: usize = 0,
        } -> isize = crate::abi::linux::generic::mm::sys_mlockall;

        Munlockall => munlockall = scarlet_unikernel_linux_munlockall {
        } -> isize = crate::abi::linux::generic::mm::sys_munlockall;

        Mincore => mincore = scarlet_unikernel_linux_mincore {
            addr: usize = 0,
            length: usize = 1,
            vec: usize = 2,
        } -> isize = crate::abi::linux::generic::mm::sys_mincore;

        Mlock2 => mlock2 = scarlet_unikernel_linux_mlock2 {
            addr: usize = 0,
            length: usize = 1,
            flags: usize = 2,
        } -> isize = crate::abi::linux::generic::mm::sys_mlock2;

        SetTidAddress => set_tid_address = scarlet_unikernel_linux_set_tid_address {
            tidptr: usize = 0,
        } -> isize = crate::abi::linux::generic::proc::sys_set_tid_address;

        SetRobustList => set_robust_list = scarlet_unikernel_linux_set_robust_list {
            head: usize = 0,
            len: usize = 1,
        } -> isize = crate::abi::linux::generic::proc::sys_set_robust_list;

        Sigaltstack => sigaltstack = scarlet_unikernel_linux_sigaltstack {
            ss: usize = 0,
            old_ss: usize = 1,
        } -> isize = crate::abi::linux::generic::signal::sys_sigaltstack;

        RtSigaction => rt_sigaction = scarlet_unikernel_linux_rt_sigaction {
            signum: usize = 0,
            act: usize = 1,
            oldact: usize = 2,
            sigsetsize: usize = 3,
        } -> isize = crate::abi::linux::generic::signal::sys_rt_sigaction;

        Ioctl => ioctl = scarlet_unikernel_linux_ioctl {
            fd: usize = 0,
            request: usize = 1,
            arg: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_ioctl;

        Writev => writev = scarlet_unikernel_linux_writev {
            fd: usize = 0,
            iov: usize = 1,
            iovcnt: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_writev;

        Readv => readv = scarlet_unikernel_linux_readv {
            fd: usize = 0,
            iov: usize = 1,
            iovcnt: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_readv;

        Lseek => lseek = scarlet_unikernel_linux_lseek {
            fd: usize = 0,
            offset: usize = 1,
            whence: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_lseek;

        Close => close = scarlet_unikernel_linux_close {
            fd: usize = 0,
        } -> isize = crate::abi::linux::generic::fs::sys_close;

        Fcntl => fcntl = scarlet_unikernel_linux_fcntl {
            fd: usize = 0,
            cmd: usize = 1,
            arg: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_fcntl;

        Dup => dup = scarlet_unikernel_linux_dup {
            oldfd: usize = 0,
        } -> isize = crate::abi::linux::generic::fs::sys_dup;

        Dup3 => dup3 = scarlet_unikernel_linux_dup3 {
            oldfd: usize = 0,
            newfd: usize = 1,
            flags: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_dup3;

        GetPid => getpid = scarlet_unikernel_linux_getpid {
        } -> isize = crate::abi::linux::generic::proc::sys_getpid;

        GetPpid => getppid = scarlet_unikernel_linux_getppid {
        } -> isize = crate::abi::linux::generic::proc::sys_getppid;

        GetTid => gettid = scarlet_unikernel_linux_gettid {
        } -> isize = crate::abi::linux::generic::proc::sys_gettid;

        GetUid => getuid = scarlet_unikernel_linux_getuid {
        } -> isize = crate::abi::linux::generic::credentials::sys_getuid;

        GetEuid => geteuid = scarlet_unikernel_linux_geteuid {
        } -> isize = crate::abi::linux::generic::credentials::sys_geteuid;

        GetGid => getgid = scarlet_unikernel_linux_getgid {
        } -> isize = crate::abi::linux::generic::credentials::sys_getgid;

        GetEgid => getegid = scarlet_unikernel_linux_getegid {
        } -> isize = crate::abi::linux::generic::credentials::sys_getegid;

        GetResUid => getresuid = scarlet_unikernel_linux_getresuid {
            ruid: usize = 0,
            euid: usize = 1,
            suid: usize = 2,
        } -> isize = crate::abi::linux::generic::credentials::sys_getresuid;

        GetResGid => getresgid = scarlet_unikernel_linux_getresgid {
            rgid: usize = 0,
            egid: usize = 1,
            sgid: usize = 2,
        } -> isize = crate::abi::linux::generic::credentials::sys_getresgid;

        Uname => uname = scarlet_unikernel_linux_uname {
            buf: usize = 0,
        } -> isize = crate::abi::linux::generic::proc::sys_uname;

        Prlimit64 => prlimit64 = scarlet_unikernel_linux_prlimit64 {
            pid: usize = 0,
            resource: usize = 1,
            new_limit: usize = 2,
            old_limit: usize = 3,
        } -> isize = crate::abi::linux::generic::proc::sys_prlimit64;

        Getrlimit => getrlimit = scarlet_unikernel_linux_getrlimit {
            resource: usize = 0,
            rlim: usize = 1,
        } -> isize = crate::abi::linux::generic::proc::sys_getrlimit;

        Sysinfo => sysinfo = scarlet_unikernel_linux_sysinfo {
            info: usize = 0,
        } -> isize = crate::abi::linux::generic::proc::sys_sysinfo;

        ClockGetres => clock_getres = scarlet_unikernel_linux_clock_getres {
            clock_id: usize = 0,
            res: usize = 1,
        } -> isize = crate::abi::linux::generic::time::sys_clock_getres;

        Gettimeofday => gettimeofday = scarlet_unikernel_linux_gettimeofday {
            tv: usize = 0,
            tz: usize = 1,
        } -> isize = crate::abi::linux::generic::time::sys_gettimeofday;

        Getrandom => getrandom = scarlet_unikernel_linux_getrandom {
            buf: usize = 0,
            buflen: usize = 1,
            flags: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_getrandom;

        Membarrier => membarrier = scarlet_unikernel_linux_membarrier {
            cmd: usize = 0,
            flags: usize = 1,
            cpu_id: usize = 2,
        } -> isize = crate::abi::linux::generic::proc::sys_membarrier;

        Prctl => prctl = scarlet_unikernel_linux_prctl {
            option: usize = 0,
            arg2: usize = 1,
            arg3: usize = 2,
            arg4: usize = 3,
            arg5: usize = 4,
        } -> isize = crate::abi::linux::generic::proc::sys_prctl;

        Getcpu => getcpu = scarlet_unikernel_linux_getcpu {
            cpu: usize = 0,
            node: usize = 1,
        } -> isize = crate::abi::linux::generic::proc::sys_getcpu;

        Getcwd => getcwd = scarlet_unikernel_linux_getcwd {
            buf: usize = 0,
            size: usize = 1,
        } -> isize = crate::abi::linux::generic::fs::sys_getcwd;

        NewFstAtAt => newfstatat = scarlet_unikernel_linux_newfstatat {
            dirfd: usize = 0,
            pathname: usize = 1,
            statbuf: usize = 2,
            flags: usize = 3,
        } -> isize = crate::abi::linux::generic::fs::sys_newfstatat;

        NewFstat => fstat = scarlet_unikernel_linux_fstat {
            fd: usize = 0,
            statbuf: usize = 1,
        } -> isize = crate::abi::linux::generic::fs::sys_newfstat;

        Statx => statx = scarlet_unikernel_linux_statx {
            dirfd: usize = 0,
            pathname: usize = 1,
            flags: usize = 2,
            mask: usize = 3,
            statxbuf: usize = 4,
        } -> isize = crate::abi::linux::generic::fs::sys_statx;

        ReadLinkAt => readlinkat = scarlet_unikernel_linux_readlinkat {
            dirfd: usize = 0,
            pathname: usize = 1,
            buf: usize = 2,
            bufsiz: usize = 3,
        } -> isize = crate::abi::linux::generic::fs::sys_readlinkat;

        Pipe2 => pipe2 = scarlet_unikernel_linux_pipe2 {
            pipefd: usize = 0,
            flags: usize = 1,
        } -> isize = crate::abi::linux::generic::pipe::sys_pipe2;

        Getrusage => getrusage = scarlet_unikernel_linux_getrusage {
            who: usize = 0,
            usage: usize = 1,
        } -> isize = crate::abi::linux::generic::proc::sys_getrusage;

        SchedSetscheduler => sched_setscheduler = scarlet_unikernel_linux_sched_setscheduler {
            pid: usize = 0,
            policy: usize = 1,
            param: usize = 2,
        } -> isize = crate::abi::linux::generic::proc::sys_sched_setscheduler;

        SchedGetaffinity => sched_getaffinity = scarlet_unikernel_linux_sched_getaffinity {
            pid: usize = 0,
            cpusetsize: usize = 1,
            mask: usize = 2,
        } -> isize = crate::abi::linux::generic::proc::sys_sched_getaffinity;

        SchedGetPriorityMax => sched_get_priority_max = scarlet_unikernel_linux_sched_get_priority_max {
            policy: usize = 0,
        } -> isize = crate::abi::linux::generic::proc::sys_sched_get_priority_max;

        SchedGetPriorityMin => sched_get_priority_min = scarlet_unikernel_linux_sched_get_priority_min {
            policy: usize = 0,
        } -> isize = crate::abi::linux::generic::proc::sys_sched_get_priority_min;

        GetGroups => getgroups = scarlet_unikernel_linux_getgroups {
            size: usize = 0,
            list: usize = 1,
        } -> isize = crate::abi::linux::generic::credentials::sys_getgroups;

        Capget => capget = scarlet_unikernel_linux_capget {
            hdrp: usize = 0,
            datap: usize = 1,
        } -> isize = crate::abi::linux::generic::credentials::sys_capget;

        Capset => capset = scarlet_unikernel_linux_capset {
            hdrp: usize = 0,
            datap: usize = 1,
        } -> isize = crate::abi::linux::generic::credentials::sys_capset;

        #[cfg(feature = "unikernel-fs")]
        OpenAt => openat = scarlet_unikernel_linux_openat {
            dirfd: usize = 0,
            pathname: usize = 1,
            flags: usize = 2,
            mode: usize = 3,
        } -> isize = crate::abi::linux::generic::fs::sys_openat;

        #[cfg(feature = "unikernel-fs")]
        MkdirAt => mkdirat = scarlet_unikernel_linux_mkdirat {
            dirfd: usize = 0,
            pathname: usize = 1,
            mode: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_mkdirat;

        #[cfg(feature = "unikernel-fs")]
        MknodAt => mknodat = scarlet_unikernel_linux_mknodat {
            dirfd: usize = 0,
            pathname: usize = 1,
            mode: usize = 2,
            dev: usize = 3,
        } -> isize = crate::abi::linux::generic::fs::sys_mknodat;

        #[cfg(feature = "unikernel-fs")]
        UnlinkAt => unlinkat = scarlet_unikernel_linux_unlinkat {
            dirfd: usize = 0,
            pathname: usize = 1,
            flags: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_unlinkat;

        #[cfg(feature = "unikernel-fs")]
        SymlinkAt => symlinkat = scarlet_unikernel_linux_symlinkat {
            target: usize = 0,
            newdirfd: usize = 1,
            linkpath: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_symlinkat;

        #[cfg(feature = "unikernel-fs")]
        LinkAt => linkat = scarlet_unikernel_linux_linkat {
            olddirfd: usize = 0,
            oldpath: usize = 1,
            newdirfd: usize = 2,
            newpath: usize = 3,
            flags: usize = 4,
        } -> isize = crate::abi::linux::generic::fs::sys_linkat;

        #[cfg(feature = "unikernel-fs")]
        RenameAt => renameat = scarlet_unikernel_linux_renameat {
            olddirfd: usize = 0,
            oldpath: usize = 1,
            newdirfd: usize = 2,
            newpath: usize = 3,
        } -> isize = crate::abi::linux::generic::fs::sys_renameat;

        #[cfg(feature = "unikernel-fs")]
        RenameAt2 => renameat2 = scarlet_unikernel_linux_renameat2 {
            olddirfd: usize = 0,
            oldpath: usize = 1,
            newdirfd: usize = 2,
            newpath: usize = 3,
            flags: usize = 4,
        } -> isize = crate::abi::linux::generic::fs::sys_renameat2;

        #[cfg(feature = "unikernel-fs")]
        Statfs => statfs = scarlet_unikernel_linux_statfs {
            pathname: usize = 0,
            buf: usize = 1,
        } -> isize = crate::abi::linux::generic::fs::sys_statfs;

        #[cfg(feature = "unikernel-fs")]
        Fstatfs => fstatfs = scarlet_unikernel_linux_fstatfs {
            fd: usize = 0,
            buf: usize = 1,
        } -> isize = crate::abi::linux::generic::fs::sys_fstatfs;

        #[cfg(feature = "unikernel-fs")]
        Ftruncate => ftruncate = scarlet_unikernel_linux_ftruncate {
            fd: usize = 0,
            length: usize = 1,
        } -> isize = crate::abi::linux::generic::fs::sys_ftruncate;

        #[cfg(feature = "unikernel-fs")]
        Fallocate => fallocate = scarlet_unikernel_linux_fallocate {
            fd: usize = 0,
            mode: usize = 1,
            offset: usize = 2,
            length: usize = 3,
        } -> isize = crate::abi::linux::generic::fs::sys_fallocate;

        #[cfg(feature = "unikernel-fs")]
        FaccessAt => faccessat = scarlet_unikernel_linux_faccessat {
            dirfd: usize = 0,
            pathname: usize = 1,
            mode: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_faccessat;

        #[cfg(feature = "unikernel-fs")]
        FaccessAt2 => faccessat2 = scarlet_unikernel_linux_faccessat2 {
            dirfd: usize = 0,
            pathname: usize = 1,
            mode: usize = 2,
            flags: usize = 3,
        } -> isize = crate::abi::linux::generic::fs::sys_faccessat2;

        #[cfg(feature = "unikernel-fs")]
        Chdir => chdir = scarlet_unikernel_linux_chdir {
            pathname: usize = 0,
        } -> isize = crate::abi::linux::generic::fs::sys_chdir;

        #[cfg(feature = "unikernel-fs")]
        Fchdir => fchdir = scarlet_unikernel_linux_fchdir {
            fd: usize = 0,
        } -> isize = crate::abi::linux::generic::fs::sys_fchdir;

        #[cfg(feature = "unikernel-fs")]
        Fchmod => fchmod = scarlet_unikernel_linux_fchmod {
            fd: usize = 0,
            mode: usize = 1,
        } -> isize = crate::abi::linux::generic::fs::sys_fchmod;

        #[cfg(feature = "unikernel-fs")]
        FchmodAt => fchmodat = scarlet_unikernel_linux_fchmodat {
            dirfd: usize = 0,
            pathname: usize = 1,
            mode: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_fchmodat;

        #[cfg(feature = "unikernel-fs")]
        FchownAt => fchownat = scarlet_unikernel_linux_fchownat {
            dirfd: usize = 0,
            pathname: usize = 1,
            owner: usize = 2,
            group: usize = 3,
            flags: usize = 4,
        } -> isize = crate::abi::linux::generic::fs::sys_fchownat;

        #[cfg(feature = "unikernel-fs")]
        Fchown => fchown = scarlet_unikernel_linux_fchown {
            fd: usize = 0,
            owner: usize = 1,
            group: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_fchown;

        #[cfg(feature = "unikernel-fs")]
        GetDents64 => getdents64 = scarlet_unikernel_linux_getdents64 {
            fd: usize = 0,
            dirp: usize = 1,
            count: usize = 2,
        } -> isize = crate::abi::linux::generic::fs::sys_getdents64;

        #[cfg(feature = "unikernel-fs")]
        Pread64 => pread64 = scarlet_unikernel_linux_pread64 {
            fd: usize = 0,
            buffer: usize = 1,
            count: usize = 2,
            offset: usize = 3,
        } -> isize = crate::abi::linux::generic::fs::sys_pread64;

        #[cfg(feature = "unikernel-fs")]
        Pwrite64 => pwrite64 = scarlet_unikernel_linux_pwrite64 {
            fd: usize = 0,
            buffer: usize = 1,
            count: usize = 2,
            offset: usize = 3,
        } -> isize = crate::abi::linux::generic::fs::sys_pwrite64;

        #[cfg(feature = "unikernel-fs")]
        Preadv => preadv = scarlet_unikernel_linux_preadv {
            fd: usize = 0,
            iov: usize = 1,
            iovcnt: usize = 2,
            offset_low: usize = 3,
            offset_high: usize = 4,
        } -> isize = crate::abi::linux::generic::fs::sys_preadv;

        #[cfg(feature = "unikernel-fs")]
        Pwritev => pwritev = scarlet_unikernel_linux_pwritev {
            fd: usize = 0,
            iov: usize = 1,
            iovcnt: usize = 2,
            offset_low: usize = 3,
            offset_high: usize = 4,
        } -> isize = crate::abi::linux::generic::fs::sys_pwritev;

        #[cfg(feature = "unikernel-fs")]
        Sendfile => sendfile = scarlet_unikernel_linux_sendfile {
            out_fd: usize = 0,
            in_fd: usize = 1,
            offset: usize = 2,
            count: usize = 3,
        } -> isize = crate::abi::linux::generic::fs::sys_sendfile;

        #[cfg(feature = "unikernel-fs")]
        Fsync => fsync = scarlet_unikernel_linux_fsync {
            fd: usize = 0,
        } -> isize = crate::abi::linux::generic::fs::sys_fsync;

        #[cfg(feature = "unikernel-fs")]
        Fdatasync => fdatasync = scarlet_unikernel_linux_fdatasync {
            fd: usize = 0,
        } -> isize = crate::abi::linux::generic::fs::sys_fsync;

        #[cfg(feature = "unikernel-fs")]
        UtimensAt => utimensat = scarlet_unikernel_linux_utimensat {
            dirfd: usize = 0,
            pathname: usize = 1,
            times: usize = 2,
            flags: usize = 3,
        } -> isize = crate::abi::linux::generic::utimens::sys_utimensat;

        #[cfg(feature = "unikernel-fs")]
        Umask => umask = scarlet_unikernel_linux_umask {
            mask: usize = 0,
        } -> isize = crate::abi::linux::generic::fs::sys_umask;

        #[cfg(feature = "unikernel-fs")]
        Mount => mount = scarlet_unikernel_linux_mount {
            source: usize = 0,
            target: usize = 1,
            filesystemtype: usize = 2,
            mountflags: usize = 3,
            data: usize = 4,
        } -> isize = crate::abi::linux::generic::fs::sys_mount;

        #[cfg(feature = "unikernel-fs")]
        Umount2 => umount2 = scarlet_unikernel_linux_umount2 {
            target: usize = 0,
            flags: usize = 1,
        } -> isize = crate::abi::linux::generic::fs::sys_umount2;

        #[cfg(feature = "unikernel-fs")]
        Flock => flock = scarlet_unikernel_linux_flock {
            fd: usize = 0,
            operation: usize = 1,
        } -> isize = crate::abi::linux::generic::fs::sys_flock;

        #[cfg(feature = "unikernel-fs")]
        Fadvise64 => fadvise64 = scarlet_unikernel_linux_fadvise64 {
            fd: usize = 0,
            offset: usize = 1,
            length: usize = 2,
            advice: usize = 3,
        } -> isize = crate::abi::linux::generic::fs::sys_fadvise64;

        #[cfg(feature = "network")]
        Socket => socket = scarlet_unikernel_linux_socket {
            domain: usize = 0,
            kind: usize = 1,
            protocol: usize = 2,
        } -> isize = crate::abi::linux::generic::socket::sys_socket;

        #[cfg(all(feature = "network", local_sockets))]
        Socketpair => socketpair = scarlet_unikernel_linux_socketpair {
            domain: usize = 0,
            kind: usize = 1,
            protocol: usize = 2,
            sv: usize = 3,
        } -> isize = crate::abi::linux::generic::socket::sys_socketpair;

        #[cfg(feature = "network")]
        Bind => bind = scarlet_unikernel_linux_bind {
            sockfd: usize = 0,
            addr: usize = 1,
            addrlen: usize = 2,
        } -> isize = crate::abi::linux::generic::socket::sys_bind;

        #[cfg(feature = "network")]
        Listen => listen = scarlet_unikernel_linux_listen {
            sockfd: usize = 0,
            backlog: usize = 1,
        } -> isize = crate::abi::linux::generic::socket::sys_listen;

        #[cfg(feature = "network")]
        Accept => accept = scarlet_unikernel_linux_accept {
            sockfd: usize = 0,
            addr: usize = 1,
            addrlen: usize = 2,
        } -> isize = crate::abi::linux::generic::socket::sys_accept;

        #[cfg(feature = "network")]
        Accept4 => accept4 = scarlet_unikernel_linux_accept4 {
            sockfd: usize = 0,
            addr: usize = 1,
            addrlen: usize = 2,
            flags: usize = 3,
        } -> isize = crate::abi::linux::generic::socket::sys_accept4;

        #[cfg(feature = "network")]
        Connect => connect = scarlet_unikernel_linux_connect {
            sockfd: usize = 0,
            addr: usize = 1,
            addrlen: usize = 2,
        } -> isize = crate::abi::linux::generic::socket::sys_connect;

        #[cfg(feature = "network")]
        GetSockname => getsockname = scarlet_unikernel_linux_getsockname {
            sockfd: usize = 0,
            addr: usize = 1,
            addrlen: usize = 2,
        } -> isize = crate::abi::linux::generic::socket::sys_getsockname;

        #[cfg(feature = "network")]
        GetPeerName => getpeername = scarlet_unikernel_linux_getpeername {
            sockfd: usize = 0,
            addr: usize = 1,
            addrlen: usize = 2,
        } -> isize = crate::abi::linux::generic::socket::sys_getpeername;

        #[cfg(feature = "network")]
        Sendto => sendto = scarlet_unikernel_linux_sendto {
            sockfd: usize = 0,
            buffer: usize = 1,
            length: usize = 2,
            flags: usize = 3,
            dest_addr: usize = 4,
            addrlen: usize = 5,
        } -> isize = crate::abi::linux::generic::socket::sys_sendto;

        #[cfg(feature = "network")]
        Recvfrom => recvfrom = scarlet_unikernel_linux_recvfrom {
            sockfd: usize = 0,
            buffer: usize = 1,
            length: usize = 2,
            flags: usize = 3,
            src_addr: usize = 4,
            addrlen: usize = 5,
        } -> isize = crate::abi::linux::generic::socket::sys_recvfrom;

        #[cfg(feature = "network")]
        SetSockopt => setsockopt = scarlet_unikernel_linux_setsockopt {
            sockfd: usize = 0,
            level: usize = 1,
            optname: usize = 2,
            optval: usize = 3,
            optlen: usize = 4,
        } -> isize = crate::abi::linux::generic::socket::sys_setsockopt;

        #[cfg(feature = "network")]
        GetSockopt => getsockopt = scarlet_unikernel_linux_getsockopt {
            sockfd: usize = 0,
            level: usize = 1,
            optname: usize = 2,
            optval: usize = 3,
            optlen: usize = 4,
        } -> isize = crate::abi::linux::generic::socket::sys_getsockopt;

        #[cfg(feature = "network")]
        Shutdown => shutdown = scarlet_unikernel_linux_shutdown {
            sockfd: usize = 0,
            how: usize = 1,
        } -> isize = crate::abi::linux::generic::socket::sys_shutdown;

        #[cfg(feature = "network")]
        Sendmsg => sendmsg = scarlet_unikernel_linux_sendmsg {
            sockfd: usize = 0,
            msg: usize = 1,
            flags: usize = 2,
        } -> isize = crate::abi::linux::generic::socket::sys_sendmsg;

        #[cfg(feature = "network")]
        Recvmsg => recvmsg = scarlet_unikernel_linux_recvmsg {
            sockfd: usize = 0,
            msg: usize = 1,
            flags: usize = 2,
        } -> isize = crate::abi::linux::generic::socket::sys_recvmsg;

        #[cfg(feature = "network")]
        Sendmmsg => sendmmsg = scarlet_unikernel_linux_sendmmsg {
            sockfd: usize = 0,
            msgvec: usize = 1,
            vlen: usize = 2,
            flags: usize = 3,
        } -> isize = crate::abi::linux::generic::socket::sys_sendmmsg;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn posix_timer(id: u64) -> Arc<PosixTimer> {
        Arc::new(PosixTimer::new(
            id,
            0,
            0,
            0,
            0,
            0,
            Arc::new(IrqSpinLock::new(signal::SignalState::new())),
        ))
    }

    #[test_case]
    fn posix_timer_table_rejects_capacity_exhaustion() {
        let mut table = PosixTimerTable::new();
        for id in 1..=MAX_POSIX_TIMERS as u64 {
            table.timers.insert(id, posix_timer(id));
        }

        assert_eq!(table.reserve_id(), None);
    }

    #[test_case]
    fn posix_timer_table_skips_collisions_across_id_wrap() {
        let mut table = PosixTimerTable::new();
        table.next_timer_id = u64::MAX;
        table.timers.insert(u64::MAX, posix_timer(u64::MAX));
        table.timers.insert(1, posix_timer(1));

        assert_eq!(table.reserve_id(), Some(2));
        assert_eq!(table.next_timer_id, 3);
    }

    #[test_case]
    fn dropping_posix_timer_table_cancels_retained_timers() {
        let timer = posix_timer(1);
        timer.state().active = true;

        {
            let mut table = PosixTimerTable::new();
            table.timers.insert(1, timer.clone());
        }

        assert!(!timer.state().active);
    }

    #[test_case]
    fn task_exit_releases_only_its_posix_timer_table_reference() {
        let mut exiting = LinuxAbi::default();
        let mut sibling = exiting.clone();
        let timer = posix_timer(1);
        timer.state().active = true;
        exiting.posix_timers.lock().timers.insert(1, timer.clone());

        exiting.release_posix_timers_on_task_exit();
        assert!(timer.state().active);

        sibling.cancel_posix_timers_on_process_exit();
        assert!(!timer.state().active);
    }
}
