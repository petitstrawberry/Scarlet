//! System call interface module.
//!
//! This module provides the system call interface for the Scarlet kernel
//! using a hybrid capability-based design that balances type safety with
//! practical usability.
//!
//! ## System Call Number Organization
//!
//! The system calls are organized into logical ranges:
//!
//! - **1-99**: Process and task management (exit, clone, exec, getpid, brk, etc.)
//! - **100-199**: Handle management operations (handle_query, handle_close, dup)
//! - **200-299**: StreamOps capability (stream_read, stream_write operations)
//! - **300-399**: FileObject capability (file_seek, file_truncate, file_metadata)
//! - **400-499**: VFS operations (vfs_open, vfs_remove, vfs_create_directory, vfs_change_directory, vfs_truncate, vfs_metadata)
//! - **500-599**: Filesystem operations (fs_mount, fs_umount, fs_pivot_root)
//! - **600-699**: IPC operations (pipe, shared memory, message queues)
//! - **700-799**: Memory mapping operations (memory_map, memory_unmap)
//! - **900-999**: Socket operations (socket_create, bind, connect, accept, etc.)
//! - **1110-1114**: Guest address spaces (create, map, unmap, run, interrupt)
//!
//! Legacy POSIX-like system calls (20-35) are maintained for backward compatibility
//! and redirect to the appropriate capability-based implementations.
//!
//! ## Current Implementation Status
//!
//! ### Process Management (1-99)
//! - Exit (1), Clone (2), Execve (3), ExecveABI (4), Waitpid (5), WaitChild (9)
//! - Getpid (7), Getppid (8), Brk (12), Sbrk (13)
//! - Session/Process Groups: CreateSession (26), GetSessionId (27),
//!   GetProcessGroupId (28), SetProcessGroup (29)
//! - Time: Sleep (20), MonotonicTime (35), SystemTime (37), SetSystemTime (52)
//! - Kernel identity: GetKernelInfo (51)
//! - Basic I/O: Putchar (16), Getchar (17)
//! - Random: GetRandom (22)
//! - ABI Zone: RegisterAbiZone (90), UnregisterAbiZone (91)
//! - Namespace: CreateNamespace (92) - Smart syscall for task/VFS isolation
//!
//! ### Handle Management (100-199)
//! - HandleQuery (100), HandleSetRole (101), HandleClose (102), HandleDuplicate (103)
//!
//! ### StreamOps Capability (200-299)
//! - StreamRead (200), StreamWrite (201)
//!
//! ### FileObject Capability (300-399)
//! - FileSeek (300), FileTruncate (301), FileMetadata (302)
//!
//! ### VFS Operations (400-499)
//! - VfsOpen (400), VfsRemove (401), VfsCreateFile (402), VfsCreateDirectory (403), VfsChangeDirectory (404), VfsTruncate (405), VfsCreateSymlink (406), VfsReadlink (407), VfsGetCwdPath (408), VfsRename (409), VfsMetadata (410), VfsCreateHardlink (411), VfsSymlinkMetadata (412)
//!
//! ### Filesystem Operations (500-599)
//! - FsMount (500), FsUmount (501), FsPivotRoot (502)
//!
//! ### IPC Operations (600-699)
//! - Pipe (600)
//! - Event Channels: Subscribe (610), Unsubscribe (611), Publish (612)
//! - Shared Memory: Create (620)
//!
//! ### Memory Mapping Operations (700-799)
//! - MemoryMap (700), MemoryUnmap (701), MemoryProtect (702)
//!
//! ### Socket Operations (900-999)
//! - SocketCreate (900), SocketBind (901), SocketListen (902), SocketConnect (903)
//! - SocketAccept (904), Socketpair (905), SocketShutdown (906)
//!
//! ### Task Event Operations (800-899)  
//! - Basic Events: Send (800), SetAction (801), Block (802)
//! - Event Status: GetPending (803), HasPending (804)
//! - Signal-like Operations: Terminate, Kill, Interrupt, etc.
//!
//! ## Design Principles
//!
//! - **Capability-based security**: Objects expose specific capabilities
//! - **Type safety**: Compile-time checking of valid operations
//! - **Backward compatibility**: Legacy APIs redirect to new implementations
//! - **Clear semantics**: Descriptive names (CreateDirectory vs mkdir)
//!
//! ## System Call Table
//!
//! The system call table maps numbers to handler functions using the
//! `syscall_table!` macro for type safety and consistency.
//!

#[cfg(not(feature = "network"))]
use self::network_stubs::{
    sys_network_clear_ipv4, sys_network_configure_ipv4, sys_network_forwarding_configure_v1,
    sys_network_list_interfaces, sys_network_list_interfaces_v2, sys_network_list_links_v1,
    sys_network_read_link_statistics_v1, sys_network_set_gateway, sys_network_set_ipv4,
    sys_network_set_netmask, sys_network_traffic_configure_v1, sys_network_update_ipv4_v1,
    sys_socket_accept, sys_socket_bind, sys_socket_bind_interface, sys_socket_connect,
    sys_socket_create, sys_socket_get_local_address, sys_socket_get_peer_address,
    sys_socket_listen, sys_socket_recvfrom, sys_socket_sendto, sys_socket_shutdown, sys_socketpair,
};
use crate::arch::Trapframe;
use crate::fs::vfs_v2::syscall::{
    sys_fs_mount, sys_fs_pivot_root, sys_fs_umount, sys_vfs_change_directory,
    sys_vfs_create_directory, sys_vfs_create_file, sys_vfs_create_hardlink, sys_vfs_create_symlink,
    sys_vfs_get_cwd_path, sys_vfs_metadata, sys_vfs_open, sys_vfs_readlink, sys_vfs_remove,
    sys_vfs_rename, sys_vfs_symlink_metadata, sys_vfs_truncate,
};
use crate::ipc::syscall::{
    sys_event_channel_create, sys_event_handler_register, sys_event_handler_register_native,
    sys_event_handler_register_native_with_restorer, sys_event_handler_unregister_native,
    sys_event_mask, sys_event_publish, sys_event_return, sys_event_send_direct,
    sys_event_send_group, sys_event_subscribe, sys_event_unsubscribe, sys_pipe,
    sys_shared_memory_create, sys_shared_memory_resize, sys_socket_recv_handle,
    sys_socket_recv_handle_and_data, sys_socket_send_handle, sys_socket_send_handle_and_data,
};
use crate::lsm::syscall::{sys_lsm_list, sys_lsm_load, sys_lsm_unload};
#[cfg(feature = "network")]
use crate::network::syscall::{
    sys_network_clear_ipv4, sys_network_configure_ipv4, sys_network_forwarding_configure_v1,
    sys_network_list_interfaces, sys_network_list_interfaces_v2, sys_network_list_links_v1,
    sys_network_read_link_statistics_v1, sys_network_set_gateway, sys_network_set_ipv4,
    sys_network_set_netmask, sys_network_traffic_configure_v1, sys_network_update_ipv4_v1,
};
#[cfg(feature = "network")]
use crate::network::syscall::{
    sys_socket_accept, sys_socket_bind, sys_socket_bind_interface, sys_socket_connect,
    sys_socket_create, sys_socket_get_local_address, sys_socket_get_peer_address,
    sys_socket_listen, sys_socket_recvfrom, sys_socket_sendto, sys_socket_shutdown, sys_socketpair,
};

/// Explicit ENOSYS stubs for socket and network syscalls when the network
/// feature is disabled. The syscall numbers remain decodable so an ABI caller
/// receives a deterministic error instead of an invalid-syscall failure.
#[cfg(not(feature = "network"))]
mod network_stubs {
    use crate::arch::Trapframe;

    const NATIVE_ENOSYS: usize = (-(38isize)) as usize;

    macro_rules! network_syscall_stubs {
        ($($name:ident),* $(,)?) => {
            $(
                pub fn $name(tf: &mut Trapframe) -> usize {
                    if let Some(task) = crate::task::mytask() {
                        tf.increment_pc_next(&task);
                    }
                    NATIVE_ENOSYS
                }
            )*
        };
    }

    network_syscall_stubs!(
        sys_network_clear_ipv4,
        sys_network_configure_ipv4,
        sys_network_forwarding_configure_v1,
        sys_network_list_interfaces,
        sys_network_list_interfaces_v2,
        sys_network_list_links_v1,
        sys_network_read_link_statistics_v1,
        sys_network_set_gateway,
        sys_network_set_ipv4,
        sys_network_set_netmask,
        sys_network_traffic_configure_v1,
        sys_network_update_ipv4_v1,
        sys_socket_accept,
        sys_socket_bind,
        sys_socket_bind_interface,
        sys_socket_connect,
        sys_socket_create,
        sys_socket_get_local_address,
        sys_socket_get_peer_address,
        sys_socket_listen,
        sys_socket_recvfrom,
        sys_socket_sendto,
        sys_socket_shutdown,
        sys_socketpair,
    );
}
use crate::object::capability::file::{sys_file_metadata, sys_file_seek, sys_file_truncate};
use crate::object::capability::memory_mapping::{
    sys_memory_map, sys_memory_protect, sys_memory_query, sys_memory_unmap,
};
use crate::object::capability::selectable::syscall::sys_poll;
use crate::object::capability::stream::{sys_stream_read, sys_stream_write};
use crate::object::handle::syscall::{
    sys_handle_close, sys_handle_control, sys_handle_duplicate, sys_handle_query,
    sys_handle_set_role,
};
use crate::random::sys_get_random;
use crate::sync::futex::{sys_futex_wait, sys_futex_wake};
use crate::task::syscall::{
    sys_brk, sys_clone, sys_create_namespace, sys_create_session, sys_execve, sys_execve_abi,
    sys_exit, sys_exit_group, sys_get_cpu_debug_info, sys_get_cpu_usage_info,
    sys_get_process_group_id, sys_get_scheduler_attr, sys_get_scheduler_state, sys_get_session_id,
    sys_get_task_cpu_affinity, sys_get_task_deadline, sys_get_task_debug_info,
    sys_get_task_info_count, sys_get_task_info_list, sys_get_task_nice, sys_get_task_util_min,
    sys_get_tls, sys_getchar, sys_getpid, sys_getppid, sys_kill, sys_monotonic_time, sys_putchar,
    sys_register_abi_zone, sys_sbrk, sys_set_process_group, sys_set_scheduler_attr,
    sys_set_task_cpu_affinity, sys_set_task_deadline, sys_set_task_nice, sys_set_task_util_min,
    sys_set_tid_address, sys_set_tls, sys_shutdown, sys_sleep, sys_system_time, sys_thread_detach,
    sys_thread_exit_cleanup, sys_unregister_abi_zone, sys_wait_child, sys_waitpid, sys_yield,
};

#[macro_use]
mod macros;

/// Decode a fixed-width Native scalar from consecutive argument slots.
pub(crate) fn u64_arg(tf: &Trapframe, first: usize) -> u64 {
    scarlet_abi::native_scalar::u64_from_words(core::array::from_fn(|i| tf.get_arg(first + i)))
}

/// Publish the high result word on RV32 and return the low/native word for
/// the existing syscall dispatcher. Call only after reading input arguments.
pub(crate) fn u64_result(_tf: &mut Trapframe, value: u64) -> usize {
    let words = scarlet_abi::native_scalar::u64_to_words(value);
    #[cfg(target_pointer_width = "32")]
    _tf.set_arg(1, words[1]);
    words[0]
}

#[cfg(test)]
#[test_case]
fn native_wide_scalars_preserve_signed_offsets_and_full_results() {
    use scarlet_abi::native_scalar::{U64_WORDS, u64_to_words};
    for value in [0, 0x1234_5678_9abc_def0, (-17i64) as u64, u64::MAX] {
        let mut tf = Trapframe::new();
        tf.set_arg(0, 42);
        for (i, word) in u64_to_words(value).into_iter().enumerate() {
            tf.set_arg(1 + i, word);
        }
        tf.set_arg(1 + U64_WORDS, 2);
        assert_eq!(u64_arg(&tf, 1), value);
        assert_eq!(tf.get_arg(0), 42);
        assert_eq!(tf.get_arg(1 + U64_WORDS), 2);
        let result = u64_result(&mut tf, value);
        // User code receives the first word as the return value and further
        // ones in the following argument registers.
        tf.set_return_value(result);
        let first = tf.get_return_value();
        tf.set_arg(0, first);
        assert_eq!(u64_arg(&tf, 0), value);
    }
}

/// Debug/Profiler system call to dump profiler statistics
#[cfg(feature = "profiler")]
fn sys_profiler_dump(tf: &mut Trapframe) -> usize {
    use crate::task::mytask;
    let caller = mytask().unwrap();
    tf.increment_pc_next(&caller);
    if caller
        .execution_restrictions
        .read()
        .kernel_addresses_hidden()
    {
        return usize::MAX;
    }
    crate::profiler::print_profiling_results();
    0
}

/// Stub implementation when profiler feature is disabled
#[cfg(not(feature = "profiler"))]
fn sys_profiler_dump(tf: &mut Trapframe) -> usize {
    use crate::task::mytask;
    tf.increment_pc_next(&mytask().unwrap());
    crate::println!("[Profiler] Not available (feature disabled)");
    0
}

#[cfg(feature = "hypervisor")]
use crate::hypervisor::syscall::{sys_shv_vcpu_create, sys_shv_vcpu_run, sys_shv_vm_create};

#[cfg(not(feature = "hypervisor"))]
fn sys_shv_vm_create(tf: &mut Trapframe) -> usize {
    use crate::task::mytask;
    tf.increment_pc_next(&mytask().unwrap());
    usize::MAX
}

#[cfg(not(feature = "hypervisor"))]
fn sys_shv_vcpu_create(tf: &mut Trapframe) -> usize {
    use crate::task::mytask;
    tf.increment_pc_next(&mytask().unwrap());
    usize::MAX
}

#[cfg(not(feature = "hypervisor"))]
fn sys_shv_vcpu_run(tf: &mut Trapframe) -> usize {
    use crate::task::mytask;
    tf.increment_pc_next(&mytask().unwrap());
    usize::MAX
}

#[cfg(address_spaces)]
use crate::address_space::{
    sys_address_space_create, sys_address_space_enter, sys_address_space_leave,
    sys_address_space_map, sys_address_space_unmap,
};

#[cfg(not(address_spaces))]
use self::address_space_stubs::{
    sys_address_space_create, sys_address_space_enter, sys_address_space_leave,
    sys_address_space_map, sys_address_space_unmap,
};

/// Entering address spaces is not implemented for this architecture or image.
#[cfg(not(address_spaces))]
mod address_space_stubs {
    use crate::{arch::Trapframe, task::mytask};

    pub(super) fn unsupported(tf: &mut Trapframe) -> usize {
        tf.increment_pc_next(&mytask().unwrap());
        usize::MAX
    }

    pub(super) use self::unsupported as sys_address_space_create;
    pub(super) use self::unsupported as sys_address_space_map;
    pub(super) use self::unsupported as sys_address_space_unmap;
    pub(super) use self::unsupported as sys_address_space_enter;
    pub(super) use self::unsupported as sys_address_space_leave;
}

syscall_table! {
    VfsViewCreate = 520 => crate::executor::syscall::sys_vfs_view_create,
    VfsViewCurrent = 521 => crate::executor::syscall::sys_vfs_view_current,
    VfsViewClone = 522 => crate::executor::syscall::sys_vfs_view_clone,
    VfsViewOpen = 523 => crate::executor::syscall::sys_vfs_view_open,
    VfsViewMount = 524 => crate::executor::syscall::sys_vfs_view_mount,
    VfsViewMountRestricted = 530 => crate::executor::syscall::sys_vfs_view_mount_restricted,
    MountNamespaceCurrent = 533 => crate::fs::vfs_v2::namespace::syscall::sys_mount_namespace_current,
    MountNamespaceJoin = 534 => crate::fs::vfs_v2::namespace::syscall::sys_mount_namespace_join,
    MountNamespaceIdentity = 535 => crate::fs::vfs_v2::namespace::syscall::sys_mount_namespace_identity,
    MountNamespaceCaptureDescendant = 537 => crate::fs::vfs_v2::namespace::syscall::sys_mount_namespace_capture_descendant,
    VfsViewSetPropagation = 531 => crate::executor::syscall::sys_vfs_view_propagation,
    VfsViewPublishFiles = 536 => crate::executor::syscall::sys_vfs_view_publish_files,
    VfsViewBindRecursive = 532 => crate::executor::syscall::sys_vfs_view_bind_recursive,
    VfsViewBind = 525 => crate::executor::syscall::sys_vfs_view_bind,
    VfsViewOverlay = 526 => crate::executor::syscall::sys_vfs_view_overlay,
    VfsViewUnmount = 527 => crate::executor::syscall::sys_vfs_view_unmount,
    VfsViewCreateDirectory = 528 => crate::executor::syscall::sys_vfs_view_mkdir,
    VfsViewRoot = 529 => crate::executor::syscall::sys_vfs_view_root,
    VfsViewRootDirectory = 538 => crate::executor::syscall::sys_vfs_view_root_directory,
    VfsViewBindRestricted = 539 => crate::executor::syscall::sys_vfs_view_bind_restricted,
    VfsViewOverlayDirectories = 540 => crate::executor::syscall::sys_vfs_view_overlay_directories,
    ResourceGroupCreate = 1330 => crate::task::resource_group::syscall::sys_resource_group_create,
    ResourceGroupCurrent = 1331 => crate::task::resource_group::syscall::sys_resource_group_current,
    ResourceGroupEnter = 1332 => crate::task::resource_group::syscall::sys_resource_group_enter,
    ResourceGroupStatus = 1333 => crate::task::resource_group::syscall::sys_resource_group_status,
    ResourceGroupRemove = 1334 => crate::task::resource_group::syscall::sys_resource_group_remove,
    ResourceGroupCpus = 1335 => crate::task::resource_group::syscall::sys_resource_group_cpus,
    ResourceGroupLeave = 1336 => crate::task::resource_group::syscall::sys_resource_group_leave,
    ProcessScopeCreate = 1320 => crate::task::process_scope::syscall::sys_process_scope_create,
    ProcessScopeEnter = 1321 => crate::task::process_scope::syscall::sys_process_scope_enter,
    ProcessScopeSetReaper = 1322 => crate::task::process_scope::syscall::sys_process_scope_set_reaper,
    ProcessScopeTerminate = 1323 => crate::task::process_scope::syscall::sys_process_scope_terminate,
    ProcessScopeStatus = 1324 => crate::task::process_scope::syscall::sys_process_scope_status,
    ShieldPolicyCreateExec = 1325 => crate::shield::syscall::sys_shield_policy_create_exec,
    ShieldBindFile = 1326 => crate::shield::syscall::sys_shield_bind_file,
    ShieldFilePolicy = 1340 => crate::shield::syscall::sys_shield_file_policy,
    ShieldCreationLabel = 1341 => crate::shield::syscall::sys_shield_creation_label,
    ShieldSocketCreationLabel = 1343 => crate::shield::syscall::sys_shield_socket_creation_label,
    ShieldRelabelFile = 1342 => crate::shield::syscall::sys_shield_relabel_file,
    ShieldPolicyExtend = 1344 => crate::shield::syscall::sys_shield_policy_extend,
    ShieldPolicyGeneration = 1345 => crate::shield::syscall::sys_shield_policy_generation,
    ShieldFilePersistence = 1346 => crate::shield::syscall::sys_shield_file_persistence,
    ShieldPolicyFactory = 1347 => crate::shield::syscall::sys_shield_policy_factory,
    ShieldFileAcl = 1348 => crate::shield::syscall::sys_shield_file_acl,
    ShieldEnterUserSession = 1349 => crate::shield::syscall::sys_enter_user_session,
    ShieldInodeAccess = 1352 => crate::shield::syscall::sys_inode_access,
    ShieldEnterGrantedSession = 1353 => crate::shield::syscall::sys_enter_granted_session,
    VmLayoutConfigure = 1350 => crate::vm::layout::syscall::configure,
    VmLayoutQuery = 1351 => crate::vm::layout::syscall::query,
    ShieldPolicyCreate = 1310 => crate::shield::syscall::sys_shield_policy_create,
    ShieldPolicyCurrent = 1311 => crate::shield::syscall::sys_shield_policy_current,
    ShieldApply = 1312 => crate::shield::syscall::sys_shield_apply,
    ShieldPolicyCreateWithTransitions = 1313 => crate::shield::syscall::sys_shield_policy_create_with_transitions,
    ShieldTransition = 1314 => crate::shield::syscall::sys_shield_transition,
    ShieldReserveExec = 1315 => crate::shield::syscall::sys_shield_reserve_exec,
    ShieldClearExec = 1316 => crate::shield::syscall::sys_shield_clear_exec,
    ShieldConstrainInformation = 1318 => crate::shield::syscall::sys_shield_constrain_information,
    ShieldInformation = 1319 => crate::shield::syscall::sys_shield_information,
    EnvironmentCreate = 1300 => crate::executor::syscall::sys_environment_create,
    EnvironmentSetRoot = 1301 => crate::executor::syscall::sys_environment_set_root,
    EnvironmentRemoveRoot = 1302 => crate::executor::syscall::sys_environment_remove_root,
    EnvironmentSeal = 1303 => crate::executor::syscall::sys_environment_seal,
    EnvironmentCurrent = 1304 => crate::executor::syscall::sys_environment_current,
    EnvironmentGetRoot = 1305 => crate::executor::syscall::sys_environment_get_root,
    EnvironmentSpawn = 1306 => crate::executor::syscall::sys_environment_spawn,
    EnvironmentExec = 1307 => crate::executor::syscall::sys_environment_exec,
    EnvironmentIsolateNetwork = 1308 => crate::executor::syscall::sys_environment_isolate_network,
    EnvironmentCreateVeth = 1309 => crate::executor::syscall::sys_environment_create_veth,
    EnvironmentConfigureIpv4 = 1360 => crate::executor::syscall::sys_environment_configure_ipv4,
    EnvironmentSetIdentity = 1361 => crate::executor::syscall::sys_environment_set_identity,
    EnvironmentSetAuthority = 1362 => crate::executor::syscall::sys_environment_set_authority,
    Invalid = 0 => |_: &mut Trapframe| {
        0
    },
    Exit = 1 => sys_exit,
    Clone = 2 => sys_clone,
    Execve = 3 => sys_execve,
    ExecveABI = 4 => sys_execve_abi,
    Waitpid = 5 => sys_waitpid,
    Kill = 6 => sys_kill,
    Getpid = 7 => sys_getpid,
    Getppid = 8 => sys_getppid,
    WaitChild = 9 => sys_wait_child,
    Brk = 12 => sys_brk,
    Sbrk = 13 => sys_sbrk,
    // BASIC I/O
    Putchar = 16 => sys_putchar,
    Getchar = 17 => sys_getchar,

    Sleep = 20 => sys_sleep,

    Yield = 21 => sys_yield,
    GetRandom = 22 => sys_get_random,

    ExitGroup = 23 => sys_exit_group, // Exit all tasks in thread group
    // Process information
    GetTaskInfoCount = 24 => sys_get_task_info_count, // Number of tasks
    GetTaskInfoList = 25 => sys_get_task_info_list,   // TaskInfo snapshots
    CreateSession = 26 => sys_create_session,
    GetSessionId = 27 => sys_get_session_id,
    GetProcessGroupId = 28 => sys_get_process_group_id,
    SetProcessGroup = 29 => sys_set_process_group,
    // TLS (Thread Local Storage) Management
    SetTls = 30 => sys_set_tls,
    GetTls = 31 => sys_get_tls,
    SetTidAddress = 32 => sys_set_tid_address,
    ThreadDetach = 33 => sys_thread_detach,
    ThreadExitCleanup = 34 => sys_thread_exit_cleanup,
    MonotonicTime = 35 => sys_monotonic_time,
    GetCpuUsageInfo = 36 => sys_get_cpu_usage_info,
    SystemTime = 37 => sys_system_time,
    SetTaskUtilMin = 38 => sys_set_task_util_min,
    GetTaskUtilMin = 39 => sys_get_task_util_min,
    SetTaskNice = 40 => sys_set_task_nice,
    GetTaskNice = 41 => sys_get_task_nice,
    SetTaskCpuAffinity = 42 => sys_set_task_cpu_affinity,
    GetTaskCpuAffinity = 43 => sys_get_task_cpu_affinity,
    SetTaskDeadline = 44 => sys_set_task_deadline,
    GetTaskDeadline = 45 => sys_get_task_deadline,
    SetSchedulerAttr = 46 => sys_set_scheduler_attr,
    GetSchedulerAttr = 47 => sys_get_scheduler_attr,
    GetSchedulerState = 48 => sys_get_scheduler_state,
    FutexWait = 49 => sys_futex_wait,
    FutexWake = 50 => sys_futex_wake,
    GetKernelInfo = 51 => crate::system::sys_get_kernel_info,
    SetSystemTime = 52 => crate::task::syscall::sys_set_system_time,
    GetMemoryInfo = 53 => crate::system::sys_get_memory_info,
    WakeDeadlineQuery = 54 => crate::system_power::wake::sys_query,
    TaskCapacityControl = 55 => crate::sched::task_capacity::sys_control,

    // ABI Zone Management
    RegisterAbiZone = 90 => sys_register_abi_zone,
    UnregisterAbiZone = 91 => sys_unregister_abi_zone,

    // Namespace Management (Scarlet-style smart syscall)
    CreateNamespace = 92 => sys_create_namespace,

    // === Handle Management ===
    HandleQuery = 100 => sys_handle_query,     // Query handle metadata/capabilities
    HandleSetRole = 101 => sys_handle_set_role, // Change handle role after creation
    HandleClose = 102 => sys_handle_close,     // Close any handle (files, pipes, etc.)
    HandleDuplicate = 103 => sys_handle_duplicate, // Duplicate any handle
    HandleGetFlags = 104 => crate::fs::vfs_v2::descriptor::sys_handle_get_flags,
    HandleSetFlags = 105 => crate::fs::vfs_v2::descriptor::sys_handle_set_flags,
    HandleCloseWithStatus = 106 => crate::fs::vfs_v2::descriptor::sys_handle_close_with_status,
    HandleDuplicateWithStatus = 107 => crate::fs::vfs_v2::descriptor::sys_handle_duplicate_with_status,
    HandleGetDescriptorFlags = 108 => crate::fs::vfs_v2::descriptor::sys_handle_get_descriptor_flags,
    HandleSetDescriptorFlags = 109 => crate::fs::vfs_v2::descriptor::sys_handle_set_descriptor_flags,
    HandleControl = 110 => sys_handle_control,  // Control operations on handles (ioctl-equivalent)

    // === StreamOps Capability ===
    // Stream operations for any KernelObject with StreamOps capability
    StreamRead = 200 => sys_stream_read,   // StreamOps::read
    StreamWrite = 201 => sys_stream_write, // StreamOps::write
    Poll = 202 => sys_poll,               // Poll handles for readiness
    StreamReadWithStatus = 203 => crate::fs::vfs_v2::descriptor::sys_stream_read_with_status,
    StreamWriteWithStatus = 204 => crate::fs::vfs_v2::descriptor::sys_stream_write_with_status,

    // === FileObject Capability ===
    // File operations for any KernelObject with FileObject capability
    FileSeek = 300 => sys_file_seek,       // FileObject::seek
    FileTruncate = 301 => sys_file_truncate, // FileObject::truncate
    FileMetadata = 302 => sys_file_metadata, // FileObject::metadata
    FileSetTimes = 303 => crate::object::capability::file::syscall::sys_file_set_times,
    FileSync = 304 => crate::object::capability::file::syscall::sys_file_sync,
    FileSeekWithStatus = 305 => crate::fs::vfs_v2::descriptor::sys_file_seek_with_status,
    FileTruncateWithStatus = 306 => crate::fs::vfs_v2::descriptor::sys_file_truncate_with_status,
    // 307 is reserved for a future metadata operation.
    FileReadAtWithStatus = 308 => crate::fs::vfs_v2::descriptor::sys_file_read_at_with_status,
    FileWriteAtWithStatus = 309 => crate::fs::vfs_v2::descriptor::sys_file_write_at_with_status,
    FileLock = 310 => crate::fs::vfs_v2::file_lock::sys_file_lock,
    FileSetMode = 311 => crate::fs::vfs_v2::descriptor::sys_file_set_mode,

    // === VFS Operations ===
    VfsOpen = 400 => sys_vfs_open,             // VFS file/directory open
    VfsRemove = 401 => sys_vfs_remove,         // Remove files or directories (unified)
    VfsCreateFile = 402 => sys_vfs_create_file, // Create regular files through VFS
    VfsCreateDirectory = 403 => sys_vfs_create_directory, // Create directories through VFS
    VfsChangeDirectory = 404 => sys_vfs_change_directory, // Change current working directory
    VfsTruncate = 405 => sys_vfs_truncate,     // Truncate file by path
    VfsCreateSymlink = 406 => sys_vfs_create_symlink, // Create symbolic links through VFS
    VfsReadlink = 407 => sys_vfs_readlink,     // Read symbolic link target through VFS
    VfsGetCwdPath = 408 => sys_vfs_get_cwd_path, // Get current working directory path
    VfsRename = 409 => sys_vfs_rename,         // Rename or move files/directories through VFS
    VfsMetadata = 410 => sys_vfs_metadata,     // Get metadata for a VFS path
    VfsCreateHardlink = 411 => sys_vfs_create_hardlink, // Create hard links through VFS
    VfsSymlinkMetadata = 412 => sys_vfs_symlink_metadata, // Metadata without following the final symlink
    VfsCanonicalize = 413 => crate::fs::vfs_v2::syscall::sys_vfs_canonicalize,
    VfsSetTimes = 414 => crate::fs::vfs_v2::syscall::sys_vfs_set_times,
    VfsMetadataWithStatus = 415 => crate::fs::vfs_v2::syscall::sys_vfs_metadata_with_status,
    VfsCreateDirectoryWithStatus = 416 => crate::fs::vfs_v2::syscall::sys_vfs_create_directory_with_status,
    VfsOpenAt = 417 => crate::fs::vfs_v2::descriptor::sys_vfs_open_at,
    VfsRemoveWithStatus = 418 => crate::fs::vfs_v2::syscall::sys_vfs_remove_with_status,
    VfsRenameWithStatus = 419 => crate::fs::vfs_v2::syscall::sys_vfs_rename_with_status,

    // === Filesystem Operations ===
    FsMount = 500 => sys_fs_mount,         // Mount filesystem
    FsUmount = 501 => sys_fs_umount,       // Unmount filesystem
    FsPivotRoot = 502 => sys_fs_pivot_root, // Change root filesystem

    // === IPC Operations ===
    Pipe = 600 => sys_pipe,                // Create pipe handles

    // Event System (Handle-based, ABI-layer only)
    EventChannelCreate = 610 => sys_event_channel_create,      // Create/open event channel (ABI use)
    EventSubscribe = 611 => sys_event_subscribe,               // Subscribe to channel (ABI use)
    EventUnsubscribe = 612 => sys_event_unsubscribe,           // Unsubscribe from channel (ABI use)
    EventPublish = 613 => sys_event_publish,                   // Publish event to channel (ABI use)
    EventHandlerRegister = 614 => sys_event_handler_register,  // Register event filter (ABI use)
    EventSendDirect = 615 => sys_event_send_direct,            // Send direct event to task (ABI use)
    EventSendGroup = 616 => sys_event_send_group,              // Send process-control event to process group

    // Shared Memory
    SharedMemoryCreate = 620 => sys_shared_memory_create,      // Create shared memory region
    InputChannelCreate = 625 => crate::device::input::virtual_device::sys_input_channel_create,
    SharedMemoryResize = 621 => sys_shared_memory_resize,      // Resize shared memory region

    // Socket Handle Transfer (similar to SCM_RIGHTS)
    SocketSendHandle = 630 => sys_socket_send_handle,          // Send kernel object handle through socket
    SocketRecvHandle = 631 => sys_socket_recv_handle,          // Receive kernel object handle from socket
    SocketSendHandleAndData = 632 => sys_socket_send_handle_and_data, // Send handle and data atomically
    SocketRecvHandleAndData = 633 => sys_socket_recv_handle_and_data, // Receive handle and data atomically

    // Scarlet Native Event Handling
    EventHandlerRegisterNative = 640 => sys_event_handler_register_native,   // Register event handler (Scarlet Native)
    EventHandlerUnregisterNative = 641 => sys_event_handler_unregister_native, // Unregister event handler (Scarlet Native)
    EventMask = 642 => sys_event_mask,                                       // Set event mask (Scarlet Native)
    EventReturn = 643 => sys_event_return,                                   // Return from event handler (Scarlet Native)
    EventHandlerRegisterNativeWithRestorer = 644 => sys_event_handler_register_native_with_restorer, // Register handler with executable event-return restorer
    NativeFaultRegister = 645 => crate::abi::scarlet::fault::sys_register,
    NativeFaultReturn = 646 => crate::abi::scarlet::fault::sys_return,


    // === Memory Mapping Operations ===
    MemoryMap = 700 => sys_memory_map,     // Memory map operation (mmap)
    MemoryUnmap = 701 => sys_memory_unmap, // Memory unmap operation (munmap)
    MemoryQuery = 703 => sys_memory_query, // Caller virtual mapping bounds
    MemoryReadWord = 704 => crate::system::sys_memory_read_word,
    MemoryProtect = 702 => sys_memory_protect, // Change existing page protections

    // === Socket Operations (Scarlet Native) ===
    SocketCreate = 900 => sys_socket_create,     // Create a socket (domain/type/protocol)
    SocketBind = 901 => sys_socket_bind,         // Bind socket to path
    SocketListen = 902 => sys_socket_listen,     // Start listening
    SocketConnect = 903 => sys_socket_connect,   // Connect to socket
    SocketAccept = 904 => sys_socket_accept,     // Accept connection
    Socketpair = 905 => sys_socketpair,          // Create socket pair
    SocketShutdown = 906 => sys_socket_shutdown, // Shutdown socket

    // === Datagram Operations (UDP/Local datagram) ===
    SocketRecvFrom = 907 => sys_socket_recvfrom, // Receive datagram with sender address
    SocketSendTo = 908 => sys_socket_sendto,     // Send datagram to specified address
    SocketBindInterface = 909 => sys_socket_bind_interface, // Select an outgoing interface

    // === Network Configuration ===
    NetworkSetIpv4 = 910 => sys_network_set_ipv4,       // Set interface IPv4 address
    NetworkSetGateway = 911 => sys_network_set_gateway, // Set default gateway
    NetworkSetNetmask = 913 => sys_network_set_netmask, // Set subnet mask
    NetworkListInterfaces = 914 => sys_network_list_interfaces, // List network interfaces
    NetworkConfigureIpv4 = 915 => sys_network_configure_ipv4, // Configure one interface
    NetworkListInterfacesV2 = 916 => sys_network_list_interfaces_v2, // List per-interface configuration
    NetworkClearIpv4 = 917 => sys_network_clear_ipv4, // Clear one interface's IPv4 configuration
    SocketGetLocalAddress = 918 => sys_socket_get_local_address, // Query local IPv4 address
    SocketGetPeerAddress = 919 => sys_socket_get_peer_address, // Query peer IPv4 address
    NetworkListLinksV1 = 920 => sys_network_list_links_v1,
    NetworkUpdateIpv4V1 = 921 => sys_network_update_ipv4_v1,
    NetworkTrafficConfigureV1 = 922 => sys_network_traffic_configure_v1,
    NetworkReadLinkStatisticsV1 = 923 => sys_network_read_link_statistics_v1,
    NetworkForwardingConfigureV1 = 924 => sys_network_forwarding_configure_v1,

    // === Task Event Operations ===

    // === System Control Operations ===
    Shutdown = 1000 => sys_shutdown,          // Shutdown the system gracefully

    // === Debug/Profiler Operations ===
    GetCpuDebugInfo = 997 => sys_get_cpu_debug_info, // Per-CPU timer/breadcrumb snapshot
    GetTaskDebugInfo = 998 => sys_get_task_debug_info, // Per-thread PC/syscall snapshot
    ProfilerDump = 999 => sys_profiler_dump, // Dump profiler statistics (debug only)

    // === Hypervisor Operations (Scarlet Native) ===
    ShvVmCreate = 1100 => sys_shv_vm_create,
    ShvVcpuCreate = 1101 => sys_shv_vcpu_create,
    ShvVcpuRun = 1102 => sys_shv_vcpu_run,

    // === Address Spaces ===
    AddressSpaceCreate = 1110 => sys_address_space_create, // Empty address space
    AddressSpaceMap = 1111 => sys_address_space_map,       // Map shared memory into it
    AddressSpaceUnmap = 1112 => sys_address_space_unmap,   // Remove a range
    AddressSpaceEnter = 1113 => sys_address_space_enter,   // Go on in it until a trap
    AddressSpaceLeave = 1114 => sys_address_space_leave,   // Have a thread leave

    // === Loadable Module Operations ===
    LsmLoad = 1200 => sys_lsm_load,
    LsmUnload = 1201 => sys_lsm_unload,
    LsmList = 1202 => sys_lsm_list,
}
