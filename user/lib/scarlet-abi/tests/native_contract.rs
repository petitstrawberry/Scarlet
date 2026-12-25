//! Representation baselines for the native userspace ABI.
//!
//! Literal sizes, offsets, and numbers deliberately do not derive their expected
//! values from the implementation. Updating this baseline requires ABI review;
//! these tests alone do not establish syscall semantics or hardware support.

use core::mem::{align_of, offset_of, size_of};
use scarlet_abi as abi;

macro_rules! assert_layout {
    ($ty:ty, $size:literal, $align:literal, { $($field:ident: $offset:literal),+ $(,)? }) => {
        assert_eq!(size_of::<$ty>(), $size, stringify!($ty));
        assert_eq!(align_of::<$ty>(), $align, stringify!($ty));
        $(assert_eq!(offset_of!($ty, $field), $offset, stringify!($field));)+
    };
}

#[test]
fn native_identifiers_and_file_metadata_layout() {
    assert_eq!(size_of::<abi::RawHandle>(), 4);
    assert_eq!(size_of::<abi::Pid>(), 4);
    assert_eq!(size_of::<abi::Tid>(), 4);
    assert_layout!(abi::RawFileMetadata, 56, 8, {
        size: 0, file_type: 8, permissions: 12, created: 16, modified: 24,
        accessed: 32, file_id: 40, link_count: 48, _reserved: 52,
    });
}

#[test]
fn filesystem_timestamp_record_layout() {
    assert_layout!(abi::fs::RawFileTimes, 24, 8, {
        version: 0, flags: 4, accessed: 8, modified: 16,
    });
    assert_eq!(abi::fs::FILE_TIMES_VERSION, 1);
    assert_eq!(abi::fs::FILE_TIMES_ACCESSED, 1);
    assert_eq!(abi::fs::FILE_TIMES_MODIFIED, 2);
    assert_eq!(abi::fs::FILE_TIMES_NOFOLLOW, 1);
}

#[test]
fn policy_update_records_and_operation_numbers_are_stable() {
    assert_layout!(abi::shield::RawPolicyUpdate,128,8,{
        version:0, flags:4, expected_generation:8, labels:16,label_count:24,
        rules:32,rule_count:40,transitions:48,transition_count:56,
        exec_transitions:64,exec_transition_count:72,file_create:80,file_create_count:88,
        file_relabel:96,file_relabel_count:104,reserved:112,
    });
    assert_eq!(abi::shield::POLICY_UPDATE_VERSION, 1);
    assert_eq!(abi::Syscall::ShieldPolicyExtend as usize, 1344);
    assert_eq!(abi::Syscall::ShieldPolicyGeneration as usize, 1345);
    assert_eq!(abi::Syscall::ShieldFilePersistence as usize, 1346);
    assert_layout!(abi::shield::RawPrincipalRangeTransition,16,4,{source:0,target:4,first:8,last:12});
    assert_layout!(abi::shield::RawPolicyUpdateWithPrincipalRanges,224,8,{base:0,principal_ranges:208,principal_range_count:216});
    assert_eq!(abi::shield::POLICY_UPDATE_PRINCIPAL_RANGES_VERSION, 3);
}

#[test]
fn persistent_file_labels_use_symbolic_names_and_isolated_domains() {
    let domain_a = [0x01; 16];
    let domain_b = [0x02; 16];
    let key_a = abi::shield::file_label_metadata_name(&domain_a);
    let key_b = abi::shield::file_label_metadata_name(&domain_b);
    assert_eq!(key_a.len(), 55);
    assert_eq!(&key_a[..23], b"trusted.scarlet.shield.".as_slice());
    assert_eq!(&key_a[23..], b"01010101010101010101010101010101".as_slice());
    assert_ne!(key_a, key_b);
    assert!(abi::shield::is_file_label_metadata_name(&key_a));
    assert!(!abi::shield::is_file_label_metadata_name(
        b"trusted.scarlet.public"
    ));

    let mut value = [0u8; abi::shield::FILE_LABEL_METADATA_MAX_BYTES];
    let length = abi::shield::encode_file_label("u:object_r:private_file:s0", &mut value).unwrap();
    assert_eq!(
        &value[..length],
        b"SLB1u:object_r:private_file:s0".as_slice()
    );
    let decoded = abi::shield::decode_file_label(&value[..length]).unwrap();
    assert_eq!(decoded, "u:object_r:private_file:s0");

    // Policy recreation may assign a different numeric ID to the same name.
    let old_policy = [(1, "u:r:init:s0"), (4, "u:object_r:private_file:s0")];
    let recreated_policy = [(1, "u:r:init:s0"), (9, "u:object_r:private_file:s0")];
    let resolve = |labels: &[(u32, &str)]| {
        labels
            .iter()
            .find_map(|(id, name)| (*name == decoded).then_some(*id))
    };
    assert_eq!(resolve(&old_policy), Some(4));
    assert_eq!(resolve(&recreated_policy), Some(9));

    // An unknown symbolic name and malformed/versionless metadata never map to
    // an implicit label. Generic xattr writers cannot target the reserved key.
    assert_eq!(resolve(&[(1, "u:r:init:s0")]), None);
    assert_eq!(abi::shield::decode_file_label(b"dangling"), None);
    assert_eq!(abi::shield::decode_file_label(b"SLB1\0"), None);
    assert!(abi::shield::encode_file_label("", &mut value).is_none());
}

#[test]
fn atomic_rename_extension_keeps_legacy_operation_number() {
    assert_eq!(abi::Syscall::VfsRename as usize, 409);
    assert_eq!(abi::Syscall::VfsRenameWithStatus as usize, 419);
    assert_eq!(abi::fs::VFS_RENAME_NOREPLACE, 1);
}

#[test]
fn environment_exec_record_layouts() {
    assert_layout!(abi::RawEnvironmentExec, 48, 8, {
        size: 0, flags: 4, argv: 8, envp: 16, cwd: 24,
        handles: 32, handle_count: 40,
    });
    assert_layout!(abi::RawEnvironmentHandleMapping, 8, 4, {
        source: 0, target: 4,
    });
}

#[test]
fn system_time_update_v1_layout() {
    assert_layout!(abi::RawSystemTimeUpdateV1, 24, 8, {
        version: 0, reserved: 4, unix_ns: 8, monotonic_ns: 16,
    });
}

#[test]
fn native_memory_query_contract() {
    assert_layout!(abi::RawMemoryInfo, 24, 8, {
        page_size: 0, total_pages: 8, free_pages: 16,
    });
    assert_eq!(abi::Syscall::GetMemoryInfo as usize, 53);
    assert_eq!(abi::Syscall::MemoryReadWord as usize, 704);
    assert_layout!(abi::RawNativeFaultContext, 304, 8, {
        version: 0, size: 8, fault_address: 16, syndrome: 24,
        registers: 32, sp: 280, pc: 288, nzcv: 296,
    });
}

#[test]
fn native_task_capacity_v1_contract() {
    assert_layout!(abi::RawTaskCapacityLimitsV1, 32, 8, {
        size: 0, version: 4, max_user_tasks: 8, max_kernel_tasks: 16, max_stack_bytes: 24,
    });
    assert_layout!(abi::RawTaskCapacitySnapshotV1, 80, 8, {
        size: 0, version: 4, max_user_tasks: 8, max_kernel_tasks: 16, max_stack_bytes: 24,
        active_user_tasks: 32, active_kernel_tasks: 40, pending_user_tasks: 48,
        pending_kernel_tasks: 56, stack_slots: 64, used_stack_slots: 72,
    });
}

#[test]
fn scheduler_v1_field_layouts() {
    assert_layout!(abi::RawTaskDeadlineParams, 24, 8, {
        runtime_ns: 0, deadline_ns: 8, period_ns: 16,
    });
    assert_layout!(abi::RawSchedulerAttrV1, 128, 8, {
        size: 0, version: 4, policy: 8, flags: 12, affinity_kind: 16,
        cpu_id: 20, nice: 24, util_min: 28, cpu_mask_ptr: 32,
        cpu_mask_bytes: 40, cpu_mask_nbits: 44, runtime_ns: 48,
        deadline_ns: 56, period_ns: 64, deadline_cpu_id: 72,
        reserved0: 76, reserved: 80,
    });
    assert_layout!(abi::RawSchedulerStateV1, 160, 8, {
        size: 0, version: 4, status: 8, policy: 12, flags: 16,
        affinity_kind: 20, configured_cpu_id: 24, current_cpu_id: 28,
        queued_cpu_id: 32, nice: 36, util_min: 40, reserved0: 44,
        fair_vruntime_ns: 48, fair_vdeadline_ns: 56, fair_slice_remaining_ns: 64,
        deadline_runtime_remaining_ns: 72, deadline_absolute_ns: 80,
        deadline_replenishment_ns: 88, deadline_admission_units: 96,
        reserved1: 100, deadline_miss_count: 104, deadline_overrun_count: 112,
        reserved: 120,
    });
}

#[test]
fn debug_snapshot_v1_field_layouts() {
    assert_eq!(abi::TASK_DEBUG_INFO_VERSION_V1, 1);
    assert_eq!(abi::CPU_DEBUG_INFO_VERSION_V1, 1);
    assert_layout!(abi::RawTaskDebugInfoV1, 64, 8, {
        size: 0, version: 4, state: 6, task_type: 7, flags: 8, cpu_id: 12,
        pid: 16, tgid: 24, observed_pc: 32, syscall_number: 40,
        syscall_pc: 48, cpu_time_ns: 56,
    });
    assert_layout!(abi::RawCpuDebugInfoV1, 64, 8, {
        size: 0, version: 4, flags: 6, cpu_id: 8, reserved: 12,
        current_task_id: 16, timer_irq_count: 24, breadcrumb_phase: 32,
        breadcrumb_aux: 40, breadcrumb_aux2: 48, timer_deadline_ns: 56,
    });
}

#[test]
fn scheduler_v1_headers_and_reserved_fields() {
    assert_eq!(abi::SCHEDULER_CONTROL_VERSION_V1, 1);
    assert_eq!(abi::RAW_SCHEDULER_ATTR_V1_SIZE, 128);
    assert_eq!(abi::RAW_SCHEDULER_STATE_V1_SIZE, 160);

    let attr = abi::RawSchedulerAttrV1::new();
    assert_eq!(attr, abi::RawSchedulerAttrV1::default());
    assert_eq!(
        (attr.size, attr.version, attr.policy, attr.flags),
        (128, 1, 0, 0)
    );
    assert_eq!(
        (attr.affinity_kind, attr.cpu_id, attr.deadline_cpu_id),
        (0, u32::MAX, u32::MAX)
    );
    assert_eq!(
        (attr.cpu_mask_ptr, attr.cpu_mask_bytes, attr.cpu_mask_nbits),
        (0, 0, 0)
    );
    assert_eq!(attr.reserved0, 0);
    assert_eq!(attr.reserved, [0; 6]);

    let state = abi::RawSchedulerStateV1::new();
    assert_eq!(state, abi::RawSchedulerStateV1::default());
    assert_eq!(
        (state.size, state.version, state.status, state.flags),
        (160, 1, 0, 0)
    );
    assert_eq!(
        (
            state.configured_cpu_id,
            state.current_cpu_id,
            state.queued_cpu_id
        ),
        (u32::MAX, u32::MAX, u32::MAX)
    );
    assert_eq!((state.reserved0, state.reserved1), (0, 0));
    assert_eq!(state.reserved, [0; 5]);
}

#[test]
fn scheduler_results_preserve_unknown_values() {
    let results = [
        abi::RawSchedulerResult::Ok,
        abi::RawSchedulerResult::BadAddress,
        abi::RawSchedulerResult::BadSize,
        abi::RawSchedulerResult::UnsupportedVersion,
        abi::RawSchedulerResult::InvalidFlags,
        abi::RawSchedulerResult::InvalidPolicy,
        abi::RawSchedulerResult::InvalidArgument,
        abi::RawSchedulerResult::CpuOffline,
        abi::RawSchedulerResult::EmptyCpuMask,
        abi::RawSchedulerResult::AdmissionFailed,
        abi::RawSchedulerResult::Busy,
        abi::RawSchedulerResult::BufferTooSmall,
        abi::RawSchedulerResult::PermissionDenied,
    ];
    for (raw, expected) in results.into_iter().enumerate() {
        assert_eq!(expected.as_raw(), raw as u32);
        assert_eq!(
            abi::RawSchedulerResult::from_raw(raw as u32),
            Some(expected)
        );
    }
    for raw in [13, u32::MAX] {
        assert_eq!(abi::RawSchedulerResult::from_raw(raw), None);
    }
    let statuses = [
        abi::RawSchedulerStatus::Unknown,
        abi::RawSchedulerStatus::Running,
        abi::RawSchedulerStatus::Queued,
        abi::RawSchedulerStatus::Blocked,
        abi::RawSchedulerStatus::Throttled,
    ];
    for (raw, expected) in statuses.into_iter().enumerate() {
        assert_eq!(expected.as_raw(), raw as u32);
        assert_eq!(
            abi::RawSchedulerStatus::from_raw(raw as u32),
            Some(expected)
        );
    }
    for raw in [5, u32::MAX] {
        let mut state = abi::RawSchedulerStateV1::new();
        state.status = raw;
        assert_eq!(state.scheduler_status(), None);
        assert_eq!(state.status, raw);
    }
}

#[test]
fn network_management_v1_layouts() {
    assert_layout!(abi::network::NetworkLinkInfoV1, 64, 8, {
        id: 0, generation: 8, name: 16, mac_address: 48,
        kind: 54, state: 55, mtu: 56, reserved: 60,
    });
    assert_layout!(abi::network::NetworkReadLinkStatisticsV1, 64, 8, {
        version: 0, size: 4, id: 8, generation: 16, rx_packets: 24,
        rx_bytes: 32, tx_packets: 40, tx_bytes: 48, layer: 56, reserved: 60,
    });
    assert_layout!(abi::network::NetworkUpdateIpv4V1, 40, 8, {
        id: 0, generation: 8, address: 16, netmask: 20, gateway: 24,
        flags: 28, metric: 32, reserved: 36,
    });
    assert_layout!(abi::network::NetworkTrafficConfigureV1, 80, 8, {
        version: 0, operation: 4, remaining: 8, subject: 16, meter: 48,
    });
    assert_layout!(abi::network::NetworkForwardingConfigureV1, 48, 8, {
        version: 0, operation: 4, source: 8, prefix_len: 12, reserved: 13,
        interface: 16,
    });
}

#[test]
fn address_space_layouts() {
    assert_layout!(abi::address_space::ThreadState, 832, 16, {
        x: 0, sp: 248, pc: 256, pstate: 264, tls: 272, fpcr: 280, fpsr: 288,
        reason: 296, syndrome: 304, address: 312, q: 320,
    });
    assert_layout!(abi::address_space::AddressSpaceMapping, 32, 8, {
        address: 0, length: 8, offset: 16, memory: 24, permissions: 28,
    });
}

#[test]
fn native_syscall_numbers() {
    // The exhaustive match also makes additions require a baseline review.
    macro_rules! check_numbers {
        ($($name:ident = $number:literal),+ $(,)?) => {{
            fn expected(syscall: abi::Syscall) -> usize {
                match syscall { $(abi::Syscall::$name => $number,)+ }
            }
            for syscall in [$(abi::Syscall::$name,)+] {
                assert_eq!(syscall as usize, expected(syscall), "{syscall:?}");
            }
        }};
    }
    check_numbers! {
        Invalid = 0, Exit = 1, Clone = 2, Execve = 3, ExecveABI = 4,
        Waitpid = 5, Kill = 6, Getpid = 7, Getppid = 8, WaitChild = 9, Brk = 12, Sbrk = 13,
        Putchar = 16, Getchar = 17, Sleep = 20, Yield = 21, GetRandom = 22,
        ExitGroup = 23, GetTaskInfoCount = 24, GetTaskInfoList = 25,
        CreateSession = 26, GetSessionId = 27, GetProcessGroupId = 28,
        SetProcessGroup = 29, SetTls = 30, GetTls = 31, SetTidAddress = 32,
        ThreadDetach = 33, ThreadExitCleanup = 34, MonotonicTime = 35,
        GetCpuUsageInfo = 36, SystemTime = 37, SetTaskUtilMin = 38,
        GetTaskUtilMin = 39, SetTaskNice = 40, GetTaskNice = 41,
        SetTaskCpuAffinity = 42, GetTaskCpuAffinity = 43,
        SetTaskDeadline = 44, GetTaskDeadline = 45, SetSchedulerAttr = 46,
        GetSchedulerAttr = 47, GetSchedulerState = 48, FutexWait = 49,
        FutexWake = 50, GetKernelInfo = 51, SetSystemTime = 52, GetMemoryInfo = 53,
        WakeDeadlineQuery = 54, TaskCapacityControl = 55,
        RegisterAbiZone = 90, UnregisterAbiZone = 91,
        CreateNamespace = 92, HandleQuery = 100, HandleSetRole = 101,
        HandleClose = 102, HandleDuplicate = 103,
        HandleGetFlags = 104, HandleSetFlags = 105,
        HandleCloseWithStatus = 106, HandleDuplicateWithStatus = 107,
        HandleGetDescriptorFlags = 108, HandleSetDescriptorFlags = 109,
        HandleControl = 110,
        StreamRead = 200, StreamWrite = 201, Poll = 202, FileSeek = 300,
        StreamReadWithStatus = 203, StreamWriteWithStatus = 204,
        FileTruncate = 301, FileMetadata = 302, FileSetTimes = 303, FileSync = 304,
        FileSeekWithStatus = 305, FileTruncateWithStatus = 306,
        FileReadAtWithStatus = 308, FileWriteAtWithStatus = 309, FileLock = 310, FileSetMode = 311,
        VfsOpen = 400, VfsRemove = 401,
        VfsCreateFile = 402, VfsCreateDirectory = 403, VfsChangeDirectory = 404,
        VfsTruncate = 405, VfsCreateSymlink = 406, VfsReadlink = 407,
        VfsGetCwdPath = 408, VfsRename = 409, VfsMetadata = 410,
        VfsCreateHardlink = 411, VfsSymlinkMetadata = 412,
        VfsCanonicalize = 413, VfsSetTimes = 414,
        VfsMetadataWithStatus = 415, VfsCreateDirectoryWithStatus = 416,
        VfsOpenAt = 417, VfsRemoveWithStatus = 418, VfsRenameWithStatus = 419,
        FsMount = 500, FsUmount = 501,
        FsPivotRoot = 502,
        VfsViewCreate = 520, VfsViewCurrent = 521, VfsViewClone = 522,
        VfsViewOpen = 523, VfsViewMount = 524, VfsViewBind = 525, VfsViewPublishFiles = 536,
        VfsViewOverlay = 526, VfsViewUnmount = 527,
        VfsViewCreateDirectory = 528, VfsViewRoot = 529,
        VfsViewRootDirectory = 538, VfsViewBindRestricted = 539,
        VfsViewOverlayDirectories = 540,
        Pipe = 600, EventSendDirect = 615,
        EventSendGroup = 616, SharedMemoryCreate = 620, SharedMemoryResize = 621, InputChannelCreate = 625,
        SocketSendHandle = 630, SocketRecvHandle = 631,
        SocketSendHandleAndData = 632, SocketRecvHandleAndData = 633,
        EventHandlerRegister = 640, EventHandlerUnregister = 641,
        EventMask = 642, EventReturn = 643, EventHandlerRegisterWithRestorer = 644,
        NativeFaultRegister = 645, NativeFaultReturn = 646,
        MemoryMap = 700, MemoryUnmap = 701, MemoryProtect = 702, MemoryQuery = 703,
        MemoryReadWord = 704, SocketCreate = 900, SocketBind = 901,
        SocketListen = 902, SocketConnect = 903, SocketAccept = 904,
        Socketpair = 905, SocketShutdown = 906, SocketRecvFrom = 907,
        SocketSendTo = 908, SocketBindInterface = 909, NetworkSetIpv4 = 910,
        NetworkSetGateway = 911, NetworkSetNetmask = 913,
        NetworkListInterfaces = 914, NetworkConfigureIpv4 = 915,
        NetworkListInterfacesV2 = 916, NetworkClearIpv4 = 917,
        SocketGetLocalAddress = 918, SocketGetPeerAddress = 919,
        NetworkListLinksV1 = 920, NetworkUpdateIpv4V1 = 921,
        NetworkTrafficConfigureV1 = 922, NetworkReadLinkStatisticsV1 = 923,
        NetworkForwardingConfigureV1 = 924,
        GetCpuDebugInfo = 997, GetTaskDebugInfo = 998, ProfilerDump = 999,
        Shutdown = 1000, ShvVmCreate = 1100, ShvVcpuCreate = 1101,
        ShvVcpuRun = 1102, AddressSpaceCreate = 1110, AddressSpaceMap = 1111,
        AddressSpaceUnmap = 1112, AddressSpaceEnter = 1113, AddressSpaceLeave = 1114, LsmLoad = 1200, LsmUnload = 1201, LsmList = 1202,
        EnvironmentCreate = 1300, EnvironmentSetRoot = 1301,
        EnvironmentRemoveRoot = 1302, EnvironmentSeal = 1303,
        EnvironmentCurrent = 1304, EnvironmentGetRoot = 1305,
        EnvironmentSpawn = 1306, EnvironmentExec = 1307,
        EnvironmentIsolateNetwork = 1308, EnvironmentCreateVeth = 1309,
        EnvironmentConfigureIpv4 = 1360,
        EnvironmentSetIdentity = 1361, EnvironmentSetAuthority = 1362,
        MountNamespaceCurrent = 533,
        MountNamespaceJoin = 534,
        MountNamespaceIdentity = 535,
        MountNamespaceCaptureDescendant = 537,
        VfsViewSetPropagation = 531,
        VfsViewBindRecursive = 532,
        VfsViewMountRestricted = 530,
        ResourceGroupCreate = 1330,
        ResourceGroupCurrent = 1331,
        ResourceGroupEnter = 1332,
        ResourceGroupStatus = 1333,
        ResourceGroupRemove = 1334,
        ResourceGroupCpus = 1335,
        ResourceGroupLeave = 1336,
        ProcessScopeCreate = 1320,
        ProcessScopeEnter = 1321,
        ProcessScopeSetReaper = 1322,
        ProcessScopeTerminate = 1323,
        ProcessScopeStatus = 1324,
        ShieldPolicyCreateExec = 1325,
        ShieldBindFile = 1326,
        ShieldFilePolicy = 1340,
        ShieldCreationLabel = 1341,
        ShieldSocketCreationLabel = 1343,
        ShieldRelabelFile = 1342,
        VmLayoutConfigure = 1350,
        VmLayoutQuery = 1351,
        ShieldPolicyCreate = 1310,
        ShieldPolicyCurrent = 1311,
        ShieldApply = 1312,
        ShieldPolicyCreateWithTransitions = 1313,
        ShieldTransition = 1314,
        ShieldReserveExec = 1315,
        ShieldClearExec = 1316,
        ShieldConstrainInformation = 1318,
        ShieldInformation = 1319,
        ShieldPolicyExtend = 1344, ShieldPolicyGeneration = 1345,
        ShieldFilePersistence = 1346,
        ShieldPolicyFactory = 1347,
        ShieldFileAcl = 1348,
        ShieldEnterUserSession = 1349,
        ShieldInodeAccess = 1352,
        ShieldEnterGrantedSession = 1353,

    }
}
