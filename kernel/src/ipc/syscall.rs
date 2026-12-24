//! IPC system calls
//!
//! This module provides system call implementations for IPC operations
//! such as pipe creation, message passing, and shared memory.

use crate::{
    arch::Trapframe,
    ipc::event::{
        Event, EventContent, EventManager, EventPayload, EventPriority, GroupTarget,
        ProcessControlType,
    },
    ipc::pipe::UnidirectionalPipe,
    ipc::shared_memory::SharedMemory,
    library::std::string::parse_c_string_from_userspace,
    library::std::usercopy::{copy_from_user, copy_to_user},
    object::KernelObject,
    object::capability::{EventSubscriber, Selectable},
    task::mytask,
};
use alloc::{string::ToString, sync::Arc, vec};

const NATIVE_EINTR: usize = (-(4isize)) as usize;
const NATIVE_EAGAIN: usize = (-(11isize)) as usize;
const NATIVE_EMSGSIZE: usize = (-(90isize)) as usize;
const NATIVE_ENOSYS: usize = (-(38isize)) as usize;

#[cfg_attr(not(feature = "network"), allow(dead_code))]
fn socket_ipc_error_result(error: crate::ipc::IpcError) -> usize {
    match error {
        crate::ipc::IpcError::ChannelEmpty | crate::ipc::IpcError::ChannelFull => NATIVE_EAGAIN,
        crate::ipc::IpcError::BufferTooSmall { .. } => NATIVE_EMSGSIZE,
        crate::ipc::IpcError::StreamError(crate::object::capability::StreamError::Interrupted) => {
            NATIVE_EINTR
        }
        _ => usize::MAX,
    }
}

#[cfg(test)]
mod socket_error_tests {
    use super::{NATIVE_EAGAIN, NATIVE_EINTR, NATIVE_EMSGSIZE, socket_ipc_error_result};
    use crate::ipc::IpcError;
    use crate::object::capability::StreamError;

    #[test_case]
    fn handle_receive_preserves_interruption_at_the_native_abi_boundary() {
        // recv_handle_blocking converts the stream interruption into IpcError.
        // It must remain distinguishable from closure and invalid handles.
        assert_eq!(
            socket_ipc_error_result(StreamError::Interrupted.into()),
            NATIVE_EINTR
        );
        assert_eq!(
            socket_ipc_error_result(IpcError::ChannelEmpty),
            NATIVE_EAGAIN
        );
        assert_eq!(
            socket_ipc_error_result(IpcError::BufferTooSmall { required: 16 }),
            NATIVE_EMSGSIZE
        );
        assert_eq!(socket_ipc_error_result(IpcError::PeerClosed), usize::MAX);
    }
}

/// sys_pipe - Create a pipe pair
///
/// Creates a unidirectional pipe with read and write ends.
///
/// Arguments:
/// - pipefd: Pointer to an array of 2 integers where file descriptors will be stored
///   - `pipefd[0]` will contain the read end file descriptor
///   - `pipefd[1]` will contain the write end file descriptor
///
/// Returns:
/// - 0 on success
/// - usize::MAX on error
pub fn sys_pipe(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let pipefd_ptr = trapframe.get_arg(0);

    // Increment PC to avoid infinite loop if pipe creation fails
    trapframe.increment_pc_next(&task);

    // Create pipe pair with default buffer size (4KB)
    const DEFAULT_PIPE_BUFFER_SIZE: usize = 4096;
    let (read_obj, write_obj) = UnidirectionalPipe::create_pair(DEFAULT_PIPE_BUFFER_SIZE);

    // Insert into handle table with explicit IPC metadata
    use crate::object::handle::{AccessMode, HandleMetadata, HandleType};

    let read_metadata = HandleMetadata {
        handle_type: HandleType::IpcChannel,
        access_mode: AccessMode::ReadOnly,
        special_semantics: None,
    };

    let write_metadata = HandleMetadata {
        handle_type: HandleType::IpcChannel,
        access_mode: AccessMode::WriteOnly,
        special_semantics: None,
    };

    let read_handle = match task
        .handle_table
        .insert_with_metadata(read_obj, read_metadata)
    {
        Ok(handle) => handle,
        Err(_) => return usize::MAX, // Too many open handles
    };

    let write_handle = match task
        .handle_table
        .insert_with_metadata(write_obj, write_metadata)
    {
        Ok(handle) => handle,
        Err(_) => {
            // Clean up the read handle if write handle allocation fails
            let _ = task.handle_table.remove(read_handle);
            return usize::MAX;
        }
    };

    let mut out = [0u8; core::mem::size_of::<u32>() * 2];
    out[..core::mem::size_of::<u32>()].copy_from_slice(&read_handle.to_le_bytes());
    out[core::mem::size_of::<u32>()..].copy_from_slice(&write_handle.to_le_bytes());
    if copy_to_user(&task, pipefd_ptr, &out).is_err() {
        let _ = task.handle_table.remove(read_handle);
        let _ = task.handle_table.remove(write_handle);
        return usize::MAX;
    }

    0 // Success
}

/// sys_pipe2 - Create a pipe pair with flags (future implementation)
///
/// Extended version of sys_pipe that supports flags for controlling
/// pipe behavior (e.g., O_NONBLOCK, O_CLOEXEC).
pub fn sys_pipe2(trapframe: &mut Trapframe) -> usize {
    let _pipefd_ptr = trapframe.get_arg(0);
    let _flags = trapframe.get_arg(1);

    // For now, just call the basic sys_pipe implementation
    // TODO: Implement flag handling
    sys_pipe(trapframe)
}

// === Event IPC (Handle-based) ===

/// Create or open an event channel by name and return a handle (EventChannel)
///
/// Arguments:
/// - name_ptr: const char* (C-string) channel name
///
/// Returns: handle on success, usize::MAX on error
pub fn sys_event_channel_create(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let name_ptr = trapframe.get_arg(0);
    trapframe.increment_pc_next(&task);

    let name = match parse_c_string_from_userspace(&task, name_ptr, 256) {
        Ok(s) => s,
        Err(_) => return usize::MAX,
    };

    let mgr = EventManager::get_manager();
    let ko = mgr.create_channel(name);
    match task.handle_table.insert(ko) {
        Ok(h) => h as usize,
        Err(_) => usize::MAX,
    }
}

/// Subscribe current task to a channel by name, returning an EventSubscription handle
///
/// Arguments:
/// - name_ptr: const char* (C-string) channel name
///
/// Returns: handle on success, usize::MAX on error
pub fn sys_event_subscribe(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let name_ptr = trapframe.get_arg(0);
    trapframe.increment_pc_next(&task);

    let name = match parse_c_string_from_userspace(&task, name_ptr, 256) {
        Ok(s) => s,
        Err(_) => return usize::MAX,
    };

    let mgr = EventManager::get_manager();
    let ko = match mgr.create_subscription(name, task.get_id() as u32) {
        Ok(ko) => ko,
        Err(_) => return usize::MAX,
    };
    match task.handle_table.insert(ko) {
        Ok(h) => h as usize,
        Err(_) => usize::MAX,
    }
}

/// Unsubscribe and close an EventSubscription handle
///
/// Arguments:
/// - sub_handle: u32 subscription handle
///
/// Returns: 0 on success, usize::MAX on error
pub fn sys_event_unsubscribe(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let handle = trapframe.get_arg(0) as u32;
    trapframe.increment_pc_next(&task);

    // Get the object first to extract identifiers
    let (channel_name, subscription_id) = match task
        .handle_table
        .get(handle)
        .and_then(KernelObject::into_event_subscription_arc)
    {
        Some(sub) => (
            sub.channel_name().to_string(),
            sub.subscription_id().to_string(),
        ),
        None => return usize::MAX,
    };

    // Remove from channel registry via EventManager helper
    let mgr = EventManager::get_manager();
    let _ = mgr.remove_subscription_from_channel(&channel_name, &subscription_id);

    // Finally remove handle (drop Arc)
    match task.handle_table.remove(handle) {
        Some(_) => 0,
        None => usize::MAX,
    }
}

/// Publish a custom integer event to a channel using a channel handle
///
/// Arguments:
/// - channel_handle: u32 (EventChannel)
/// - event_id: u32 (custom event id in "user" namespace)
/// - payload: isize (integer payload)
///
/// Returns: 0 on success, usize::MAX on error
pub fn sys_event_publish(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let channel_handle = trapframe.get_arg(0) as u32;
    let event_id = trapframe.get_arg(1) as u32;
    let payload_val = trapframe.get_arg(2) as isize as i64;
    trapframe.increment_pc_next(&task);

    let ko = match task.handle_table.get(channel_handle) {
        Some(obj) => obj,
        None => return usize::MAX,
    };

    let channel = match ko.as_event_channel() {
        Some(ch) => ch,
        None => return usize::MAX,
    };

    let ev = Event::channel(
        channel.name().to_string(),
        EventContent::Custom {
            namespace: "user".into(),
            event_id,
        },
        false,
        EventPriority::Normal,
        EventPayload::Integer(payload_val),
    );

    match channel.broadcast_to_subscribers(ev) {
        Ok(()) => 0,
        Err(_) => usize::MAX,
    }
}

/// Register a filter on an EventSubscription handle
///
/// Arguments:
/// - sub_handle: u32
/// - handler_id: usize
/// - filter_kind: u32
///   - 0: All
///   - 1: Sender(param0)
///   - 2: EventId(param0)
///   - 3: DirectType(param0)
/// - param0: u32 (used depending on filter_kind)
pub fn sys_event_handler_register(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let sub_handle = trapframe.get_arg(0) as u32;
    let handler_id = trapframe.get_arg(1);
    let filter_kind = trapframe.get_arg(2) as u32;
    let param0 = trapframe.get_arg(3) as u32;
    trapframe.increment_pc_next(&task);

    let ko = match task.handle_table.get(sub_handle) {
        Some(obj) => obj,
        None => return usize::MAX,
    };
    let sub = match ko.as_event_subscription() {
        Some(s) => s,
        None => return usize::MAX,
    };

    use crate::ipc::event::{EventFilter, EventTypeFilter};
    let filter = match filter_kind {
        0 => EventFilter::All,
        1 => EventFilter::Sender(param0),
        2 => EventFilter::EventId(param0),
        3 => EventFilter::EventType(EventTypeFilter::Direct(param0)),
        _ => EventFilter::All,
    };

    match sub.register_filter(filter, handler_id) {
        Ok(()) => 0,
        Err(_) => usize::MAX,
    }
}

/// Send a direct process control event to a target task
///
/// Arguments:
/// - target_tid: u32
/// - kind: u32 (0=Terminate,1=Kill,2=Stop,3=Continue,4=Interrupt,5=Quit,
///   6=Hangup,7=ChildExit,8=PipeBroken,9=Alarm,10=IoReady,
///   11=TerminalStop,12=TerminalInput,13=TerminalOutput,14=WindowChange,
///   1000+=Custom("user", kind-1000))
/// - reliable: u32 (0/1)
/// - priority: u32 (1=Low,2=Normal,3=High,4=Critical)
pub fn sys_event_send_direct(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };
    let target_id = trapframe.get_arg(0);
    let kind = trapframe.get_arg(1) as u32;
    let reliable = trapframe.get_arg(2) as u32 != 0;
    let prio_raw = trapframe.get_arg(3) as u32;
    trapframe.increment_pc_next(&task);

    let priority = match prio_raw {
        1 => EventPriority::Low,
        3 => EventPriority::High,
        4 => EventPriority::Critical,
        _ => EventPriority::Normal,
    };

    let Some(target) = task.get_namespace().resolve_global_id(target_id) else {
        return usize::MAX;
    };
    let target = target as u32;

    let event = if kind >= 1000 {
        Event::direct_custom(
            target,
            "user".into(),
            kind - 1000,
            priority,
            reliable,
            EventPayload::Empty,
        )
    } else {
        let ptype = match kind {
            0 => ProcessControlType::Terminate,
            1 => ProcessControlType::Kill,
            2 => ProcessControlType::Stop,
            3 => ProcessControlType::Continue,
            4 => ProcessControlType::Interrupt,
            5 => ProcessControlType::Quit,
            6 => ProcessControlType::Hangup,
            7 => ProcessControlType::ChildExit,
            8 => ProcessControlType::PipeBroken,
            9 => ProcessControlType::Alarm,
            10 => ProcessControlType::IoReady,
            11 => ProcessControlType::TerminalStop,
            12 => ProcessControlType::TerminalInput,
            13 => ProcessControlType::TerminalOutput,
            14 => ProcessControlType::WindowChange,
            256..=511 => ProcessControlType::User(kind - 256),
            _ => ProcessControlType::Terminate,
        };
        Event::direct_process_control(target, ptype, priority, reliable)
    };

    let mgr = EventManager::get_manager();
    match mgr.send_event(event) {
        Ok(()) => 0,
        Err(_) => usize::MAX,
    }
}

/// Send a process-control event to a process group.
///
/// Arguments:
/// - group_id: Namespace-local process group ID. 0 means the caller's group.
/// - kind: Process-control event kind.
/// - reliable: Non-zero requests reliable delivery.
/// - priority: 1=low, 2=normal, 3=high, 4=critical.
///
/// Returns:
/// - 0 on success
/// - usize::MAX on error
pub fn sys_event_send_group(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };
    let group_id = trapframe.get_arg(0);
    let kind = trapframe.get_arg(1) as u32;
    let reliable = trapframe.get_arg(2) as u32 != 0;
    let prio_raw = trapframe.get_arg(3) as u32;
    trapframe.increment_pc_next(&task);

    let priority = match prio_raw {
        1 => EventPriority::Low,
        3 => EventPriority::High,
        4 => EventPriority::Critical,
        _ => EventPriority::Normal,
    };

    let ptype = match kind {
        0 => ProcessControlType::Terminate,
        1 => ProcessControlType::Kill,
        2 => ProcessControlType::Stop,
        3 => ProcessControlType::Continue,
        4 => ProcessControlType::Interrupt,
        5 => ProcessControlType::Quit,
        6 => ProcessControlType::Hangup,
        7 => ProcessControlType::ChildExit,
        8 => ProcessControlType::PipeBroken,
        9 => ProcessControlType::Alarm,
        10 => ProcessControlType::IoReady,
        11 => ProcessControlType::TerminalStop,
        12 => ProcessControlType::TerminalInput,
        13 => ProcessControlType::TerminalOutput,
        14 => ProcessControlType::WindowChange,
        _ => return usize::MAX,
    };

    let global_group_id = if group_id == 0 {
        task.get_process_group_id()
    } else {
        let Some(global_task_id) = task.get_namespace().resolve_global_id(group_id) else {
            return usize::MAX;
        };
        let Some(group_leader) = crate::sched::scheduler::get_task_by_id(global_task_id) else {
            return usize::MAX;
        };
        if group_leader.get_process_group_id() != global_task_id {
            return usize::MAX;
        }
        global_task_id
    };

    let event = Event::group(
        GroupTarget::TaskGroup(global_group_id as u32),
        EventContent::ProcessControl(ptype),
        priority,
        reliable,
        EventPayload::Empty,
    );

    let mgr = EventManager::get_manager();
    match mgr.send_event(event) {
        Ok(()) => 0,
        Err(_) => usize::MAX,
    }
}

/// sys_shared_memory_create - Create a shared memory object
///
/// Creates a shared memory region that can be mapped into multiple processes.
///
/// Arguments:
/// - size: Size of the shared memory region in bytes
/// - permissions: Access permissions (read/write/execute flags)
///   - 0x1: Read permission
///   - 0x2: Write permission
///   - 0x4: Execute permission
///
/// Returns:
/// - Handle to the shared memory object on success
/// - usize::MAX on error
pub fn sys_shared_memory_create(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let size = trapframe.get_arg(0);
    let permissions = trapframe.get_arg(1);

    // Increment PC to avoid infinite loop if creation fails
    trapframe.increment_pc_next(&task);

    // Validate size (must be non-zero and reasonable)
    if size == 0 || size > 1024 * 1024 * 1024 {
        // Max 1GB
        return usize::MAX;
    }

    // Create the shared memory object
    #[cfg(feature = "hosted")]
    let shmem =
        SharedMemory::new_with_granule(size, permissions, task.vm_manager.user_mapping_page_size());
    #[cfg(not(feature = "hosted"))]
    let shmem = SharedMemory::new(size, permissions);
    let shmem = match shmem {
        Ok(shmem) => shmem,
        Err(_) => return usize::MAX,
    };

    // Wrap in KernelObject
    let kernel_obj = KernelObject::from_shared_memory_object(Arc::new(shmem));

    // Insert into handle table with IPC metadata
    use crate::object::handle::{AccessMode, HandleMetadata, HandleType};

    let metadata = HandleMetadata {
        handle_type: HandleType::IpcChannel,
        access_mode: if permissions & 0x3 == 0x3 {
            AccessMode::ReadWrite
        } else if permissions & 0x2 != 0 {
            AccessMode::WriteOnly
        } else {
            AccessMode::ReadOnly
        },
        special_semantics: None,
    };

    let handle = match task.handle_table.insert_with_metadata(kernel_obj, metadata) {
        Ok(handle) => handle,
        Err(_) => return usize::MAX, // Too many open handles
    };

    handle as usize
}

/// sys_shared_memory_resize - Resize a shared memory object
///
/// # Arguments
///
/// * `trapframe` - Register state containing the shared-memory handle and new size.
///
/// # Returns
///
/// Zero on success or `usize::MAX` on error.
pub fn sys_shared_memory_resize(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let handle = trapframe.get_arg(0) as u32;
    let size = trapframe.get_arg(1);

    if super::shared_memory::LOG_SHARED_MEMORY_RESIZE {
        crate::println!("[sys_shared_memory_resize] handle={} size={}", handle, size);
    }

    trapframe.increment_pc_next(&task);

    let kernel_obj = match task.handle_table.get(handle) {
        Some(obj) => obj,
        None => {
            if super::shared_memory::LOG_SHARED_MEMORY_RESIZE {
                crate::println!("[sys_shared_memory_resize] handle not found");
            }
            return usize::MAX;
        }
    };

    let shared_memory = match kernel_obj.as_shared_memory() {
        Some(obj) => obj,
        None => {
            if super::shared_memory::LOG_SHARED_MEMORY_RESIZE {
                crate::println!("[sys_shared_memory_resize] not a shared memory object");
            }
            return usize::MAX;
        }
    };

    if let Err(e) = shared_memory.resize(size) {
        if super::shared_memory::LOG_SHARED_MEMORY_RESIZE {
            crate::println!("[sys_shared_memory_resize] resize failed: {}", e);
        }
        return usize::MAX;
    }

    if super::shared_memory::LOG_SHARED_MEMORY_RESIZE {
        crate::println!(
            "[sys_shared_memory_resize] SUCCESS new_size={}",
            shared_memory.size()
        );
    }
    0
}

/// sys_socket_send_handle - Send a kernel object handle through a socket
///
/// Transfers a kernel object (like SharedMemoryObject) to another task
/// through a connected socket, similar to Unix SCM_RIGHTS functionality.
/// Uses dup() semantics - the handle is duplicated, not moved, so both
/// sender and receiver will have independent references to the same object.
///
/// Arguments:
/// - socket_handle: Handle to the connected socket
/// - object_handle: Handle to the kernel object to send (remains valid after send)
///
/// Returns:
/// - 0 on success
/// - usize::MAX on error
pub fn sys_socket_send_handle(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let socket_handle = trapframe.get_arg(0) as u32;
    let object_handle = trapframe.get_arg(1) as u32;

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);

    #[cfg(not(feature = "network"))]
    {
        let _ = (&task, trapframe);
        return NATIVE_ENOSYS;
    }

    #[cfg(feature = "network")]
    {
        // Get the socket object (LocalSocket-only)
        let socket_obj = match task
            .handle_table
            .get(socket_handle)
            .and_then(KernelObject::into_socket_arc)
        {
            Some(socket) => socket,
            None => return usize::MAX, // Invalid socket handle
        };

        use crate::network::local::LocalSocket;
        let local_socket = match LocalSocket::from_socket_object(socket_obj.as_ref()) {
            Some(s) => s,
            None => return usize::MAX, // Not a LocalSocket
        };

        // Get the kernel object to send with dup semantics
        // Use clone_for_dup() to properly increment reference counts for objects like Pipes
        let (object, metadata) = match task.handle_table.clone_for_dup(object_handle) {
            Some(entry) => entry,
            None => return usize::MAX, // Invalid object handle
        };

        // Send the handle through the socket
        local_socket
            .send_handle(object, metadata)
            .map(|()| 0)
            .unwrap_or_else(socket_ipc_error_result)
    }
}

/// sys_socket_recv_handle - Receive a kernel object handle from a socket
///
/// Receives a kernel object that was sent by a peer task through a
/// connected socket.
///
/// Arguments:
/// - socket_handle: Handle to the connected socket
///
/// Returns:
/// - Handle to the received kernel object on success
/// - `-EAGAIN` if the socket is non-blocking and no handle is first in order
/// - `-EINTR` if a process-control event interrupts the blocking receive
/// - usize::MAX on error (no handle available or other error)
pub fn sys_socket_recv_handle(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let socket_handle = trapframe.get_arg(0) as u32;

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);

    #[cfg(not(feature = "network"))]
    {
        let _ = (&task, trapframe);
        return NATIVE_ENOSYS;
    }

    #[cfg(feature = "network")]
    {
        // Get the socket object (LocalSocket-only)
        let socket_obj = match task
            .handle_table
            .get(socket_handle)
            .and_then(KernelObject::into_socket_arc)
        {
            Some(socket) => socket,
            None => return usize::MAX, // Invalid socket handle
        };

        // Block only while the ordered receive queue is empty. If another segment
        // type is first, recv_handle_blocking returns EAGAIN instead of skipping it.
        use crate::network::local::LocalSocket;
        let local_socket = match LocalSocket::from_socket_object(socket_obj.as_ref()) {
            Some(s) => s,
            None => return usize::MAX, // Not a LocalSocket
        };

        let received = if local_socket.is_nonblocking() {
            local_socket.recv_handle()
        } else {
            local_socket.recv_handle_blocking(task.get_id(), trapframe)
        };
        let (object, metadata) = match received {
            Ok(entry) => entry,
            Err(error) => return socket_ipc_error_result(error),
        };

        let Ok((object, metadata)) = crate::shield::access::receive_handle(&task, object, metadata)
        else {
            return usize::MAX;
        };
        // Insert the received object into this task's handle table
        match task.handle_table.insert_with_metadata(object, metadata) {
            Ok(handle) => handle as usize,
            Err(_) => usize::MAX, // Too many open handles
        }
    }
}

/// sys_socket_send_handle_and_data - Send a kernel object handle and data atomically
///
/// Sends one boundary-preserving record containing a duplicated kernel object
/// handle and its associated bytes. The record is ordered with ordinary byte
/// writes and handle-only transfers on the same local socket.
///
/// Arguments:
/// - socket_handle: Handle to the connected socket
/// - object_handle: Handle to the kernel object to send
/// - data_ptr: Pointer to the data buffer
/// - data_len: Length of the data buffer
///
/// Returns:
/// - 0 on success
/// - `-EAGAIN` if the peer queue is full
/// - `-EMSGSIZE` if the record exceeds the supported maximum
/// - usize::MAX on other errors
pub fn sys_socket_send_handle_and_data(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let socket_handle = trapframe.get_arg(0) as u32;
    let object_handle = trapframe.get_arg(1) as u32;
    let data_ptr = trapframe.get_arg(2);
    let data_len = trapframe.get_arg(3);

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);

    #[cfg(not(feature = "network"))]
    {
        let _ = (&task, trapframe);
        return NATIVE_ENOSYS;
    }

    #[cfg(feature = "network")]
    {
        // Get the socket object (LocalSocket-only)
        let socket_obj = match task
            .handle_table
            .get(socket_handle)
            .and_then(KernelObject::into_socket_arc)
        {
            Some(socket) => socket,
            None => return usize::MAX, // Invalid socket handle
        };

        use crate::network::local::LocalSocket;
        let local_socket = match LocalSocket::from_socket_object(socket_obj.as_ref()) {
            Some(s) => s,
            None => return usize::MAX, // Not a LocalSocket
        };

        // Get the kernel object to send with dup semantics
        let (object, metadata) = match task.handle_table.clone_for_dup(object_handle) {
            Some(entry) => entry,
            None => return usize::MAX, // Invalid object handle
        };

        if data_len > crate::network::local::MAX_HANDLE_DATA_RECORD_SIZE {
            return NATIVE_EMSGSIZE;
        }

        let mut data = vec![0u8; data_len];
        if data_len != 0 && copy_from_user(&task, data_ptr, &mut data).is_err() {
            return usize::MAX;
        }

        local_socket
            .send_handle_and_data(object, metadata, &data)
            .map(|()| 0)
            .unwrap_or_else(socket_ipc_error_result)
    }
}

/// sys_socket_recv_handle_and_data - Receive a kernel object handle and data atomically
///
/// Receives both a kernel object handle and data in a single atomic operation.
/// This is the counterpart to send_handle_and_data.
///
/// Arguments:
/// - socket_handle: Handle to the connected socket
/// - handle_ptr: Pointer to store the received handle (output)
/// - data_ptr: Pointer to store the received data (output)
/// - max_data_len: Capacity of the destination buffer
/// - required_len_ptr: Optional pointer receiving the complete record length
///
/// Returns:
/// - Number of bytes received on success
/// - `-EAGAIN` if no handle-and-data record is first in receive order
/// - `-EMSGSIZE` if the destination is too small; the record remains queued
/// - usize::MAX on other errors
pub fn sys_socket_recv_handle_and_data(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let socket_handle = trapframe.get_arg(0) as u32;
    let handle_ptr = trapframe.get_arg(1);
    let data_ptr = trapframe.get_arg(2);
    let max_data_len = trapframe.get_arg(3);
    let required_len_ptr = trapframe.get_arg(4);

    // Increment PC to avoid infinite loop
    trapframe.increment_pc_next(&task);

    #[cfg(not(feature = "network"))]
    {
        let _ = (&task, trapframe);
        return NATIVE_ENOSYS;
    }

    #[cfg(feature = "network")]
    {
        // Get the socket object (LocalSocket-only)
        let socket_obj = match task
            .handle_table
            .get(socket_handle)
            .and_then(KernelObject::into_socket_arc)
        {
            Some(socket) => socket,
            None => return usize::MAX, // Invalid socket handle
        };

        use crate::network::local::LocalSocket;
        let local_socket = match LocalSocket::from_socket_object(socket_obj.as_ref()) {
            Some(s) => s,
            None => return usize::MAX, // Not a LocalSocket
        };

        if handle_ptr == 0 || (max_data_len != 0 && data_ptr == 0) {
            return usize::MAX;
        }

        // Receive handle and data atomically. A blocking socket waits for a
        // record, as recv_handle does: a server may read a connection it has just
        // accepted before the client has sent anything.
        let received = if local_socket.is_nonblocking() {
            local_socket.recv_handle_and_data(max_data_len)
        } else {
            local_socket.recv_handle_and_data_blocking(max_data_len, task.get_id(), trapframe)
        };
        let (object, metadata, data) = match received {
            Ok(entry) => entry,
            Err(crate::ipc::IpcError::BufferTooSmall { required }) => {
                if required_len_ptr != 0
                    && copy_to_user(&task, required_len_ptr, &required.to_le_bytes()).is_err()
                {
                    return usize::MAX;
                }
                return NATIVE_EMSGSIZE;
            }
            Err(error) => return socket_ipc_error_result(error),
        };

        if required_len_ptr != 0
            && copy_to_user(&task, required_len_ptr, &data.len().to_le_bytes()).is_err()
        {
            return usize::MAX;
        }

        let Ok((object, metadata)) = crate::shield::access::receive_handle(&task, object, metadata)
        else {
            return usize::MAX;
        };
        // Insert the received object into this task's handle table
        let new_handle = match task.handle_table.insert_with_metadata(object, metadata) {
            Ok(h) => h,
            Err(_) => return usize::MAX, // Too many open handles
        };

        // Write the handle value to userspace
        // Write the data to userspace
        if !data.is_empty() {
            if copy_to_user(&task, data_ptr, &data).is_err() {
                let _ = task.handle_table.remove(new_handle);
                return usize::MAX;
            }
        }

        // Publish the handle only after the complete record payload is copied.
        if copy_to_user(&task, handle_ptr, &new_handle.to_le_bytes()).is_err() {
            let _ = task.handle_table.remove(new_handle);
            return usize::MAX;
        }

        data.len()
    }
}

// === Scarlet Native Event Handling System Calls ===

/// Register a user-space event handler for Scarlet Native ABI
///
/// Arguments:
/// - content_type: u8 (0=ProcessControl, 1=Message, 2=Notification, 3=Custom)
/// - handler_addr: usize (user-space function address)
/// - synchronous: u32 (0=async, 1=sync)
/// - is_default: u32 (0=specific handler, 1=default handler)
///
/// Returns:
/// - 0 on success
/// - usize::MAX on error
pub fn sys_event_handler_register_native(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let content_type = trapframe.get_arg(0) as u8;
    let handler_addr = trapframe.get_arg(1);
    let synchronous = trapframe.get_arg(2) != 0;
    let is_default = trapframe.get_arg(3) != 0;

    if content_type > 3 || handler_addr == 0 {
        trapframe.increment_pc_next(&task);
        return usize::MAX;
    }

    trapframe.increment_pc_next(&task);

    let result = task.with_default_abi_mut(|abi, _task| {
        if let Some(scarlet_abi) = abi
            .as_any_mut()
            .downcast_mut::<crate::abi::scarlet::ScarletAbi>()
        {
            if is_default {
                scarlet_abi.set_default_event_handler(handler_addr, synchronous, None);
            } else {
                // Legacy registrations cannot name an executable restorer.
                scarlet_abi.register_event_handler(content_type, handler_addr, synchronous, None);
            }
            Ok(())
        } else {
            Err("Not a Scarlet Native ABI")
        }
    });

    match result {
        Ok(()) => 0,
        Err(_) => usize::MAX,
    }
}

/// Register a user-space event handler with an executable event-return restorer.
///
/// Arguments:
/// - content_type: u8 (0=ProcessControl, 1=Message, 2=Notification, 3=Custom)
/// - handler_addr: usize (user-space function address)
/// - synchronous: u32 (0=async, 1=sync)
/// - is_default: u32 (0=specific handler, 1=default handler)
/// - restorer_addr: usize (executable user-space `event_return` trampoline)
///
/// Returns:
/// - 0 on success
/// - usize::MAX on error
pub fn sys_event_handler_register_native_with_restorer(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let content_type = trapframe.get_arg(0) as u8;
    let handler_addr = trapframe.get_arg(1);
    let synchronous = trapframe.get_arg(2) != 0;
    let is_default = trapframe.get_arg(3) != 0;
    let restorer_addr = trapframe.get_arg(4);

    if content_type > 3
        || handler_addr == 0
        || restorer_addr == 0
        || !task.vm_manager.is_user_instruction_address(handler_addr)
        || !task.vm_manager.is_user_instruction_address(restorer_addr)
    {
        trapframe.increment_pc_next(&task);
        return usize::MAX;
    }

    trapframe.increment_pc_next(&task);

    let result = task.with_default_abi_mut(|abi, _task| {
        if let Some(scarlet_abi) = abi
            .as_any_mut()
            .downcast_mut::<crate::abi::scarlet::ScarletAbi>()
        {
            if is_default {
                scarlet_abi.set_default_event_handler(
                    handler_addr,
                    synchronous,
                    Some(restorer_addr),
                );
            } else {
                scarlet_abi.register_event_handler(
                    content_type,
                    handler_addr,
                    synchronous,
                    Some(restorer_addr),
                );
            }
            Ok(())
        } else {
            Err("Not a Scarlet Native ABI")
        }
    });

    match result {
        Ok(()) => 0,
        Err(_) => usize::MAX,
    }
}

/// Unregister a user-space event handler
///
/// Arguments:
/// - content_type: u8 (handler to unregister)
///
/// Returns:
/// - 0 on success
/// - usize::MAX on error
pub fn sys_event_handler_unregister_native(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let content_type = trapframe.get_arg(0) as u8;
    trapframe.increment_pc_next(&task);

    let result = task.with_default_abi_mut(|abi, _task| {
        if let Some(scarlet_abi) = abi
            .as_any_mut()
            .downcast_mut::<crate::abi::scarlet::ScarletAbi>()
        {
            scarlet_abi.unregister_event_handler(content_type);
            Ok(())
        } else {
            Err("Not a Scarlet Native ABI")
        }
    });

    match result {
        Ok(()) => 0,
        Err(_) => usize::MAX,
    }
}

/// Set event mask for blocking events
///
/// Arguments:
/// - operation: u32 (0=block, 1=unblock, 2=set_all, 3=clear_all)
/// - event_kind: u32 (0=ProcessControl, 1=Notification, 2=All)
/// - event_subtype: u32 (specific ProcessControl type; interpreted as a concrete
///   `ProcessControlType` value when `event_kind == 0`)
///
/// Notes:
/// - To affect all events, use `event_kind = 2` (All) and/or operations 2/3
///   (`set_all` / `clear_all`). There is no special "0 for all" subtype value.
///
/// Returns:
/// - 0 on success
/// - usize::MAX on error
pub fn sys_event_mask(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let operation = trapframe.get_arg(0) as u32;
    let event_kind = trapframe.get_arg(1) as u32;
    let event_subtype = trapframe.get_arg(2) as u32;
    trapframe.increment_pc_next(&task);

    let result = task.with_default_abi_mut(|abi, _task| {
        if let Some(scarlet_abi) = abi
            .as_any_mut()
            .downcast_mut::<crate::abi::scarlet::ScarletAbi>()
        {
            match operation {
                0 => {
                    // Block
                    match event_kind {
                        0 => {
                            // ProcessControl
                            let ptype = subtype_to_process_control(event_subtype);
                            scarlet_abi.event_mask.block_process_control(ptype);
                        }
                        2 => {
                            // All
                            scarlet_abi.event_mask.block_all();
                        }
                        1 => {
                            // Notification masking not yet implemented
                            return Err("Notification masking not implemented");
                        }
                        _ => {
                            // Unknown event kind
                            return Err("Invalid event_kind");
                        }
                    }
                }
                1 => {
                    // Unblock
                    match event_kind {
                        0 => {
                            // ProcessControl
                            let ptype = subtype_to_process_control(event_subtype);
                            scarlet_abi.event_mask.unblock_process_control(ptype);
                        }
                        2 => {
                            // All
                            scarlet_abi.event_mask.unblock_all();
                        }
                        1 => {
                            // Notification unmasking not yet implemented
                            return Err("Notification masking not implemented");
                        }
                        _ => {
                            // Unknown event kind
                            return Err("Invalid event_kind");
                        }
                    }
                    // Pending events are delivered by the common user-return hook after
                    // syscall return-value finalization.
                }
                2 => {
                    // Set all (block all)
                    scarlet_abi.event_mask.block_all();
                }
                3 => {
                    // Clear all (unblock all)
                    scarlet_abi.event_mask.unblock_all();
                    // Pending events are delivered by the common user-return hook after
                    // syscall return-value finalization.
                }
                _ => return Err("Invalid operation"),
            }
            Ok(())
        } else {
            Err("Not a Scarlet Native ABI")
        }
    });

    match result {
        Ok(()) => 0,
        Err(_) => usize::MAX,
    }
}

/// Return from event handler (restores saved context)
///
/// This should be called by the event handler trampoline
/// to return control to the interrupted code.
///
/// Returns:
/// - Does not return normally (switches context)
/// - usize::MAX on error
/// Restore context saved by `ScarletAbi::invoke_user_handler` and resume
/// the interrupted code.  Delegates to the arch-specific `ScarletAbi::event_return`.
pub fn sys_event_return(trapframe: &mut Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    match crate::abi::scarlet::ScarletAbi::event_return(trapframe, &task) {
        // The dispatcher stores this as the result: keep the restored register.
        Ok(()) => trapframe.get_return_value(),
        Err(_) => usize::MAX,
    }
}

/// Helper function to convert subtype number to ProcessControlType
fn subtype_to_process_control(subtype: u32) -> ProcessControlType {
    match subtype {
        0 => ProcessControlType::Terminate,
        1 => ProcessControlType::Kill,
        2 => ProcessControlType::Stop,
        3 => ProcessControlType::Continue,
        4 => ProcessControlType::Interrupt,
        5 => ProcessControlType::Quit,
        6 => ProcessControlType::Hangup,
        7 => ProcessControlType::ChildExit,
        8 => ProcessControlType::PipeBroken,
        9 => ProcessControlType::Alarm,
        10 => ProcessControlType::IoReady,
        11 => ProcessControlType::TerminalStop,
        12 => ProcessControlType::TerminalInput,
        13 => ProcessControlType::TerminalOutput,
        14 => ProcessControlType::WindowChange,
        n if n >= 256 => ProcessControlType::User(n - 256),
        n => ProcessControlType::User(n - 15),
    }
}
