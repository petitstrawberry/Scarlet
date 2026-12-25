//! Local Socket Implementation
//!
//! This module implements local (Unix-like) domain sockets for inter-process
//! communication through named socket paths in the filesystem namespace.
//!
//! # Design
//!
//! - **Named Sockets**: Sockets can be bound to filesystem paths
//! - **Connection Oriented**: Uses stream sockets for reliable, ordered data transfer
//! - **NetworkManager Integration**: Uses global NetworkManager for socket registry
//! - **Direct Buffer Management**: Uses VecDeque for efficient data queuing
//!
//! # Socket States
//!
//! 1. **Unconnected**: Initial state after creation
//! 2. **Bound**: Socket bound to a local address
//! 3. **Listening**: Server socket accepting connections
//! 4. **Connected**: Client socket or accepted connection

#[path = "local_datagram.rs"]
mod datagram;
pub(crate) use datagram::MAX_MESSAGE_BYTES as MAX_DATAGRAM_BYTES;

use crate::sync::IrqRwSpinLock;
use alloc::{
    collections::VecDeque,
    format,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::any::Any;

use crate::sched::scheduler::get_task_by_id;

use super::{
    LocalSocketAddress, NetworkManager, ShutdownHow, SocketAddress, SocketControl, SocketDomain,
    SocketError, SocketObject, SocketProtocol, SocketState, SocketType,
};
use crate::ipc::StreamIpcOps;
use crate::object::capability::{
    ControlOps, ReadyInterest, ReadySet, SelectWaitOutcome, Selectable, StreamError, StreamOps,
};
use crate::object::{KernelObject, handle::HandleMetadata};
use crate::sync::park::current_id;
use crate::sync::{Waker, waker::WaitResult};

const LOCALSOCKET_LOG: bool = false;

macro_rules! localsocket_log {
    ($($arg:tt)*) => {
        if LOCALSOCKET_LOG {
            crate::println!($($arg)*);
        }
    };
}

/// Maximum queued byte-stream data per socket (64 KiB).
const MAX_STREAM_BUFFER_SIZE: usize = 64 * 1024;

/// A sequenced packet must fit in one stream record.
pub(crate) const MAX_SEQPACKET_MESSAGE_SIZE: usize = MAX_STREAM_BUFFER_SIZE;

/// Maximum size of one handle-and-data record.
///
/// SWS permits a 1 MiB payload behind its 8-byte frame header. Keeping the
/// complete frame in one record preserves the protocol frame boundary.
pub const MAX_HANDLE_DATA_RECORD_SIZE: usize = 1024 * 1024 + 8;

/// Maximum total handle-and-data payload queued per socket.
const MAX_HANDLE_DATA_QUEUE_SIZE: usize = MAX_HANDLE_DATA_RECORD_SIZE;

/// The native timeout controls use signed millisecond values in the ABI.
const MAX_SOCKET_TIMEOUT_MS: u64 = i32::MAX as u64;

/// Maximum number of handles that can be queued for transfer
/// This prevents unbounded memory growth from DoS attacks
pub(crate) const MAX_HANDLE_QUEUE_SIZE: usize = 64;

fn local_socket_registry_name(addr: &LocalSocketAddress) -> String {
    if addr.is_abstract() {
        let mut name = String::new();
        name.push('\0');
        name.push_str(addr.path());
        name
    } else {
        addr.path().to_string()
    }
}

/// The address a bind published, withdrawn again if the bind fails.
enum Published {
    Path(super::SocketPathBinding),
    Abstract(Arc<NetworkManager>),
}

/// Publish a local address for `socket` and bind the socket to it.
///
/// An abstract name enters the current network domain's abstract registry. A
/// pathname creates a socket
/// inode in `vfs`, which identifies the socket for later connections.
///
/// # Arguments
///
/// * `socket` - Socket being bound. Its handle-table `Arc` is published.
/// * `address` - Abstract name or pathname.
/// * `vfs` - Filesystem view that resolves a pathname.
/// * `replace_stale` - Replace a socket inode that no live socket is bound
///   to. Native binding keeps this behavior; Linux reports `EADDRINUSE`.
///
/// # Returns
///
/// `Ok(())` once the address is published and the socket is bound. On error
/// neither the address nor the socket state is changed.
pub(crate) fn bind_local_address(
    socket: &Arc<dyn SocketObject>,
    address: &LocalSocketAddress,
    vfs: &crate::fs::vfs_v2::manager::VfsManager,
    replace_stale: bool,
) -> Result<(), SocketError> {
    if socket.state() != SocketState::Unconnected {
        return Err(SocketError::AlreadyConnected);
    }
    // Pathnames are reached through the filesystem from any network domain,
    // as on Linux; abstract names belong to the binding task's domain.
    let manager = NetworkManager::get_manager();
    let name = local_socket_registry_name(address);
    let binding = if address.is_abstract() {
        // A task without network has no abstract namespace.
        let network = NetworkManager::current().ok_or(SocketError::AddressNotAvailable)?;
        let local = LocalSocket::from_socket_object(socket.as_ref())
            .ok_or(SocketError::InvalidOperation)?;
        {
            // The first bind attempt names the domain; a racing bind of the
            // same socket fails in socket.bind below.
            let mut name_network = local.name_network.write();
            if name_network.is_none() {
                *name_network = Some(Arc::downgrade(&network));
            }
        }
        network.register_named_socket(&name, Arc::clone(socket))?;
        Published::Abstract(network)
    } else {
        Published::Path(manager.bind_socket_path(vfs, address.path(), socket, replace_stale)?)
    };
    if let Err(error) = socket.bind(&SocketAddress::Local(address.clone())) {
        // A concurrent bind of the same socket may own another address;
        // withdraw only the one published here.
        match binding {
            Published::Path(binding) => {
                manager.release_socket_path(binding, socket.as_ref());
                let _ = vfs.remove(address.path());
            }
            Published::Abstract(network) => network.unregister_named_socket(&name, socket.as_ref()),
        }
        return Err(error);
    }
    Ok(())
}

fn local_socket_address_from_registry_name(name: &str) -> LocalSocketAddress {
    if let Some(abstract_name) = name.strip_prefix('\0') {
        LocalSocketAddress::from_abstract(abstract_name)
            .unwrap_or_else(|_| LocalSocketAddress::unnamed())
    } else {
        LocalSocketAddress::from_path(name).unwrap_or_else(|_| LocalSocketAddress::unnamed())
    }
}

pub(crate) fn datagram_source_address(name: &str) -> LocalSocketAddress {
    local_socket_address_from_registry_name(name)
}

/// Immutable sender snapshot; receiving after exit or an identity change must
/// not consult the sender's current task or manufacture a privileged identity.
#[derive(Clone, Debug)]
pub struct SocketCredentials {
    manages_devices: bool,
    pub process_id: usize,
    namespace: Option<Arc<crate::task::namespace::TaskNamespace>>,
    local_id: usize,
    pub identity: crate::shield::identity::ActiveIdentity,
    pub subject: Option<crate::shield::Subject>,
}
impl PartialEq for SocketCredentials {
    fn eq(&self, other: &Self) -> bool {
        self.process_id == other.process_id
            && self.manages_devices == other.manages_devices
            && self.identity == other.identity
            && self.local_id == other.local_id
            && match (&self.subject, &other.subject) {
                (Some(a), Some(b)) => a.same_identity(b),
                (None, None) => true,
                _ => false,
            }
            && match (&self.namespace, &other.namespace) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}
impl Eq for SocketCredentials {}
impl SocketCredentials {
    pub fn pid_in(&self, namespace: &Arc<crate::task::namespace::TaskNamespace>) -> usize {
        if self
            .namespace
            .as_ref()
            .is_some_and(|saved| Arc::ptr_eq(saved, namespace))
        {
            self.local_id
        } else {
            namespace.resolve_local_id(self.process_id).unwrap_or(0)
        }
    }

    pub(crate) fn unknown() -> Self {
        use crate::shield::identity::*;
        Self {
            manages_devices: false,
            process_id: 0,
            subject: None,
            namespace: None,
            local_id: 0,
            identity: ActiveIdentity {
                principal: Principal(u32::MAX),
                group: Group(u32::MAX),
            },
        }
    }
}

enum SocketSegment {
    Bytes {
        data: VecDeque<u8>,
        sender: SocketCredentials,
    },
    Handle(KernelObject, HandleMetadata),
    HandleData {
        object: KernelObject,
        metadata: HandleMetadata,
        data: Vec<u8>,
        sender: SocketCredentials,
    },
}

struct SocketQueue {
    segments: VecDeque<SocketSegment>,
    stream_bytes: usize,
    record_bytes: usize,
    handles: usize,
}

impl SocketQueue {
    fn new() -> Self {
        Self {
            segments: VecDeque::new(),
            stream_bytes: 0,
            record_bytes: 0,
            handles: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    fn peek_record(&self, output: &mut [u8]) -> Option<usize> {
        for segment in &self.segments {
            match segment {
                SocketSegment::Handle(_, _) => continue,
                SocketSegment::Bytes { data, .. } => {
                    for (out, byte) in output.iter_mut().zip(data.iter()) {
                        *out = *byte;
                    }
                    return Some(data.len());
                }
                SocketSegment::HandleData { data, .. } => {
                    let count = output.len().min(data.len());
                    output[..count].copy_from_slice(&data[..count]);
                    return Some(data.len());
                }
            }
        }
        None
    }

    fn push_bytes(
        &mut self,
        data: &[u8],
        sender: SocketCredentials,
        coalesce: bool,
    ) -> Result<(), StreamError> {
        if self.stream_bytes.saturating_add(data.len()) > MAX_STREAM_BUFFER_SIZE {
            return Err(StreamError::WouldBlock);
        }

        if coalesce {
            if let Some(SocketSegment::Bytes {
                data: bytes,
                sender: prior,
            }) = self.segments.back_mut()
                && *prior == sender
            {
                bytes.extend(data.iter().copied());
                self.stream_bytes += data.len();
                return Ok(());
            }
        }
        self.segments.push_back(SocketSegment::Bytes {
            data: data.iter().copied().collect(),
            sender,
        });
        self.stream_bytes += data.len();
        Ok(())
    }

    fn read_bytes(&mut self, output: &mut [u8]) -> Option<(usize, SocketCredentials)> {
        let SocketSegment::Bytes {
            data: bytes,
            sender,
        } = self.segments.front_mut()?
        else {
            return None;
        };

        let sender = sender.clone();

        let bytes_to_read = output.len().min(bytes.len());
        for slot in output.iter_mut().take(bytes_to_read) {
            if let Some(byte) = bytes.pop_front() {
                *slot = byte;
            }
        }
        self.stream_bytes -= bytes_to_read;

        if bytes.is_empty() {
            self.segments.pop_front();
        }
        Some((bytes_to_read, sender))
    }

    fn push_handle(
        &mut self,
        object: KernelObject,
        metadata: HandleMetadata,
    ) -> Result<(), crate::ipc::IpcError> {
        if self.handles >= MAX_HANDLE_QUEUE_SIZE {
            return Err(crate::ipc::IpcError::ChannelFull);
        }

        self.segments
            .push_back(SocketSegment::Handle(object, metadata));
        self.handles += 1;
        Ok(())
    }

    fn push_handles_data(
        &mut self,
        mut handles: Vec<(KernelObject, HandleMetadata)>,
        data: &[u8],
        sender: SocketCredentials,
    ) -> Result<(), crate::ipc::IpcError> {
        use crate::ipc::IpcError;

        if handles.is_empty() {
            return Err(IpcError::InvalidState);
        }
        if data.len() > MAX_HANDLE_DATA_RECORD_SIZE {
            return Err(IpcError::BufferTooSmall {
                required: data.len(),
            });
        }
        let handle_count = handles.len();
        if self.handles.saturating_add(handle_count) > MAX_HANDLE_QUEUE_SIZE
            || self.record_bytes.saturating_add(data.len()) > MAX_HANDLE_DATA_QUEUE_SIZE
        {
            return Err(IpcError::ChannelFull);
        }

        let (last_object, last_metadata) = handles.pop().ok_or(IpcError::InvalidState)?;
        for (object, metadata) in handles {
            self.segments
                .push_back(SocketSegment::Handle(object, metadata));
        }
        self.segments.push_back(SocketSegment::HandleData {
            object: last_object,
            metadata: last_metadata,
            data: data.to_vec(),
            sender,
        });
        self.record_bytes += data.len();
        self.handles += handle_count;
        Ok(())
    }

    fn pop_handle(&mut self) -> Option<(KernelObject, HandleMetadata)> {
        if !matches!(self.segments.front(), Some(SocketSegment::Handle(_, _))) {
            return None;
        }

        let Some(SocketSegment::Handle(object, metadata)) = self.segments.pop_front() else {
            return None;
        };
        self.handles -= 1;
        Some((object, metadata))
    }

    fn pop_handle_data(
        &mut self,
        capacity: usize,
    ) -> Result<(KernelObject, HandleMetadata, Vec<u8>), crate::ipc::IpcError> {
        use crate::ipc::IpcError;

        let required = match self.segments.front() {
            Some(SocketSegment::HandleData { data, .. }) => data.len(),
            _ => return Err(IpcError::ChannelEmpty),
        };
        if required > capacity {
            return Err(IpcError::BufferTooSmall { required });
        }

        let Some(SocketSegment::HandleData {
            object,
            metadata,
            data,
            ..
        }) = self.segments.pop_front()
        else {
            return Err(IpcError::ChannelEmpty);
        };
        self.record_bytes -= data.len();
        self.handles -= 1;
        Ok((object, metadata, data))
    }

    /// Receive one Linux SCM_RIGHTS message, including every descriptor that
    /// preceded its payload in the ordered queue.
    fn pop_handles_data_batch(
        &mut self,
        data_capacity: usize,
        handle_capacity: usize,
    ) -> Result<
        (
            Vec<(KernelObject, HandleMetadata)>,
            Vec<u8>,
            SocketCredentials,
        ),
        crate::ipc::IpcError,
    > {
        use crate::ipc::IpcError;

        let mut handle_count = 0;
        let mut data_len = None;
        for segment in &self.segments {
            match segment {
                SocketSegment::Handle(_, _) => handle_count += 1,
                SocketSegment::HandleData { data, .. } => {
                    handle_count += 1;
                    data_len = Some(data.len());
                    break;
                }
                SocketSegment::Bytes { .. } => return Err(IpcError::ChannelEmpty),
            }
        }
        let data_len = data_len.ok_or(IpcError::ChannelEmpty)?;
        if data_len > data_capacity {
            return Err(IpcError::BufferTooSmall { required: data_len });
        }
        if handle_count > handle_capacity {
            return Err(IpcError::BufferTooSmall {
                required: handle_count,
            });
        }

        let mut handles = Vec::with_capacity(handle_count);
        for _ in 1..handle_count {
            let Some(SocketSegment::Handle(object, metadata)) = self.segments.pop_front() else {
                unreachable!("checked handle sequence before consuming it")
            };
            handles.push((object, metadata));
        }
        let Some(SocketSegment::HandleData {
            object,
            metadata,
            data,
            sender,
        }) = self.segments.pop_front()
        else {
            unreachable!("checked final handle-data segment before consuming it")
        };
        handles.push((object, metadata));
        self.record_bytes -= data.len();
        self.handles -= handle_count;
        Ok((handles, data, sender))
    }
}

/// Shared ordered receive queue for socket data and transferred handles.
struct SocketBuffer {
    /// Ordered byte, handle, and handle-with-data segments.
    queue: IrqRwSpinLock<SocketQueue>,
    /// Flag indicating this buffer has been closed (peer shutdown)
    closed: IrqRwSpinLock<bool>,
}

impl SocketBuffer {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            queue: IrqRwSpinLock::new(SocketQueue::new()),
            closed: IrqRwSpinLock::new(false),
        })
    }
}

/// Local Socket Implementation
///
/// This socket type provides local (Unix-like) domain socket functionality.
/// It uses VecDeque buffers internally for data transfer and integrates with
/// the NetworkManager for socket registry.
pub struct LocalSocket {
    /// Socket type (Stream, Datagram, etc.)
    socket_type: SocketType,
    datagrams: Arc<datagram::Inbox>,

    /// Weak self reference (initialized when wrapped in Arc)
    ///
    /// This is used to establish peer relationships in methods that only
    /// have `&self` (e.g., connect()), where we still need an `Arc<Self>`.
    self_weak: IrqRwSpinLock<Weak<LocalSocket>>,

    /// Socket protocol
    protocol: SocketProtocol,

    /// Current socket state
    state: IrqRwSpinLock<SocketState>,

    /// Local address (if bound)
    local_addr: IrqRwSpinLock<Option<String>>,

    /// Network domain that holds this socket's abstract name, if it has one.
    name_network: IrqRwSpinLock<Option<Weak<NetworkManager>>>,

    /// Peer address (if connected)
    peer_addr: IrqRwSpinLock<Option<String>>,

    // Socket identity is captured at creation, independently of process credentials.
    security_label: Option<crate::shield::socket::Label>,
    peer_security_label: IrqRwSpinLock<Option<crate::shield::socket::Label>>,

    /// Global thread-group leader ID whose credentials own this endpoint.
    ///
    /// For connection-oriented sockets this is captured by `listen()` or
    /// `connect()`, matching the point where Linux snapshots peer credentials.
    owner_credentials: IrqRwSpinLock<Option<SocketCredentials>>,

    /// Global thread-group leader ID at the other end of the connection.
    peer_credentials: IrqRwSpinLock<Option<SocketCredentials>>,

    /// Read buffer: data received from peer (shared with peer for writing)
    read_buffer: IrqRwSpinLock<Arc<SocketBuffer>>,

    /// Write buffer reference: shared with peer socket for writing
    /// When we write, we push to peer's read_buffer
    peer_read_buffer: IrqRwSpinLock<Option<Arc<SocketBuffer>>>,

    /// Peer socket reference (for waking read waiters)
    peer_socket: IrqRwSpinLock<Option<Weak<LocalSocket>>>,

    /// Backlog queue for listening sockets
    /// Contains pending connections waiting to be accepted
    backlog: IrqRwSpinLock<Vec<Arc<LocalSocket>>>,

    /// Maximum backlog size (set by listen())
    max_backlog: IrqRwSpinLock<usize>,

    /// Waker for blocking accept() operations
    accept_waker: Waker,

    /// Waker for blocking read() operations
    read_waker: Waker,

    /// Waker for blocking recv_handle() operations
    handle_waker: Waker,

    /// Waker for writers blocked on peer receive-buffer capacity.
    write_waker: Waker,

    /// Nonblocking I/O flag
    nonblocking: IrqRwSpinLock<bool>,

    /// Receive timeout in milliseconds; zero waits indefinitely.
    read_timeout_ms: IrqRwSpinLock<u64>,

    /// Send timeout in milliseconds; zero waits indefinitely.
    write_timeout_ms: IrqRwSpinLock<u64>,

    /// Whether recvmsg should attach the sending process credentials.
    passcred: IrqRwSpinLock<bool>,
}

impl LocalSocket {
    pub(crate) fn init_self_weak(this: &Arc<Self>) {
        *this.self_weak.write() = Arc::downgrade(this);
    }

    fn upgrade_peer(&self) -> Option<Arc<Self>> {
        let peer = self.peer_socket.read();
        peer.as_ref().and_then(Weak::upgrade)
    }

    fn wake_peer_writer(&self) {
        if let Some(peer) = self.upgrade_peer() {
            peer.write_waker.wake_all();
        }
    }

    /// Safely downcast a SocketObject to LocalSocket using Any trait
    ///
    /// Returns None if the socket is not a LocalSocket.
    /// This is completely safe and does not use any unsafe code.
    #[cfg(local_sockets)]
    pub fn from_socket_object(socket: &dyn SocketObject) -> Option<&Self> {
        // Use SocketObject's as_any() to get &dyn Any
        socket.as_any().downcast_ref::<LocalSocket>()
    }

    /// No socket is local in an image without the component, so what callers
    /// would do with one is not linked.
    #[cfg(not(local_sockets))]
    #[inline(always)]
    pub fn from_socket_object(_socket: &dyn SocketObject) -> Option<&Self> {
        None
    }

    /// Create a new local socket
    ///
    /// # Arguments
    ///
    /// * `socket_type` - Socket type (Stream, Datagram, etc.)
    /// * `protocol` - Socket protocol
    ///
    /// # Returns
    ///
    /// A new socket in the Unconnected state
    #[cfg(test)]
    pub fn new(socket_type: SocketType, protocol: SocketProtocol) -> Self {
        Self::new_labeled(socket_type, protocol, None)
    }
    pub fn try_new(socket_type: SocketType, protocol: SocketProtocol) -> Result<Self, SocketError> {
        let label =
            crate::shield::socket::current_label().map_err(|_| SocketError::PermissionDenied)?;
        Ok(Self::new_labeled(socket_type, protocol, label))
    }
    fn new_labeled(
        socket_type: SocketType,
        protocol: SocketProtocol,
        label: Option<crate::shield::Subject>,
    ) -> Self {
        Self {
            socket_type,
            datagrams: datagram::Inbox::new(),
            protocol,
            state: IrqRwSpinLock::new(SocketState::Unconnected),
            local_addr: IrqRwSpinLock::new(None),
            peer_addr: IrqRwSpinLock::new(None),
            security_label: label.map(crate::shield::socket::Label::from_subject),
            name_network: IrqRwSpinLock::new(None),
            peer_security_label: IrqRwSpinLock::new(None),
            owner_credentials: IrqRwSpinLock::new(None),
            peer_credentials: IrqRwSpinLock::new(None),
            read_buffer: IrqRwSpinLock::new(SocketBuffer::new()),
            peer_read_buffer: IrqRwSpinLock::new(None),
            peer_socket: IrqRwSpinLock::new(None),
            backlog: IrqRwSpinLock::new(Vec::new()),
            max_backlog: IrqRwSpinLock::new(0),
            accept_waker: Waker::new_interruptible("socket_accept"),
            read_waker: Waker::new_interruptible("socket_read"),
            handle_waker: Waker::new_interruptible("socket_handle"),
            write_waker: Waker::new_interruptible("socket_write"),
            self_weak: IrqRwSpinLock::new(Weak::new()),
            nonblocking: IrqRwSpinLock::new(false),
            read_timeout_ms: IrqRwSpinLock::new(0),
            write_timeout_ms: IrqRwSpinLock::new(0),
            passcred: IrqRwSpinLock::new(false),
        }
    }

    /// Return the global thread-group leader ID captured for the connected peer.
    ///
    /// # Returns
    ///
    /// The peer process ID, or `None` for a socket that has no credential
    /// snapshot yet.
    pub fn peer_process_id(&self) -> Option<usize> {
        self.peer_credentials()
            .map(|cred| cred.process_id)
            .filter(|pid| *pid != 0)
    }
    /// The network domain holding this socket's abstract name, while both exist.
    pub(crate) fn name_network(&self) -> Option<Arc<NetworkManager>> {
        self.name_network.read().as_ref()?.upgrade()
    }

    pub fn security_label(&self) -> Option<crate::shield::Subject> {
        self.security_label
            .as_ref()
            .and_then(|label| label.subject())
    }
    pub fn peer_security_label(&self) -> Option<crate::shield::Subject> {
        self.peer_security_label
            .read()
            .as_ref()
            .and_then(|label| label.subject())
    }
    pub fn peer_credentials(&self) -> Option<SocketCredentials> {
        self.peer_credentials.read().clone()
    }
    fn current_credentials(active: bool) -> SocketCredentials {
        let Some(task) = crate::task::mytask() else {
            return SocketCredentials::unknown();
        };
        let creds = task.credentials.read();
        let identity = if active {
            creds.identity()
        } else {
            crate::shield::identity::ActiveIdentity {
                principal: creds.principals().base,
                group: creds.groups().base,
            }
        };
        SocketCredentials {
            manages_devices: creds.permits(crate::shield::identity::MANAGE_DEVICES),
            subject: task.security_subject.read().clone(),
            process_id: task.get_thread_group_id(),
            local_id: task
                .get_namespace()
                .resolve_local_id(task.get_thread_group_id())
                .unwrap_or(0),
            namespace: Some(task.get_namespace()),
            identity,
        }
    }

    pub fn set_passcred(&self, enabled: bool) {
        *self.passcred.write() = enabled;
    }

    fn timeout_ms_to_ns(timeout_ms: u64) -> Option<u64> {
        (timeout_ms != 0).then(|| crate::timer::ms_to_ns(timeout_ms))
    }

    fn read_timeout_ns(&self) -> Option<u64> {
        Self::timeout_ms_to_ns(*self.read_timeout_ms.read())
    }

    fn write_timeout_ns(&self) -> Option<u64> {
        Self::timeout_ms_to_ns(*self.write_timeout_ms.read())
    }

    fn timeout_deadline(timeout_ns: Option<u64>) -> Option<u64> {
        timeout_ns.map(|timeout| crate::timer::get_time_ns().saturating_add(timeout))
    }

    fn remaining_timeout_ns(deadline: Option<u64>) -> Option<u64> {
        deadline.map(|deadline| deadline.saturating_sub(crate::timer::get_time_ns()))
    }

    fn set_read_timeout_ms(&self, timeout_ms: usize) -> Result<(), SocketError> {
        let timeout_ms = u64::try_from(timeout_ms).map_err(|_| SocketError::InvalidArgument)?;
        if timeout_ms > MAX_SOCKET_TIMEOUT_MS {
            return Err(SocketError::InvalidArgument);
        }
        *self.read_timeout_ms.write() = timeout_ms;
        Ok(())
    }

    fn set_write_timeout_ms(&self, timeout_ms: usize) -> Result<(), SocketError> {
        let timeout_ms = u64::try_from(timeout_ms).map_err(|_| SocketError::InvalidArgument)?;
        if timeout_ms > MAX_SOCKET_TIMEOUT_MS {
            return Err(SocketError::InvalidArgument);
        }
        *self.write_timeout_ms.write() = timeout_ms;
        Ok(())
    }

    pub fn passcred(&self) -> bool {
        *self.passcred.read()
    }

    /// Send a KernelObject handle through this socket
    ///
    /// This is LocalSocket-only (SCM_RIGHTS equivalent) and uses dup() semantics.
    ///
    /// # Arguments
    ///
    /// * `object` - Duplicated kernel object to transfer.
    /// * `metadata` - Exact handle-scoped metadata to preserve for the receiver.
    ///
    /// # Returns
    ///
    /// `Ok(())` when queued, otherwise an IPC error.
    pub fn send_handle(
        &self,
        object: KernelObject,
        metadata: HandleMetadata,
    ) -> Result<(), crate::ipc::IpcError> {
        if self.is_datagram() {
            return Err(crate::ipc::IpcError::InvalidState);
        }

        use crate::ipc::IpcError;

        // Verify socket is connected
        if *self.state.read() != SocketState::Connected {
            return Err(IpcError::InvalidState);
        }

        let peer = self.upgrade_peer().ok_or(IpcError::PeerClosed)?;

        let peer_buffer = peer.read_buffer.read();
        if *peer_buffer.closed.read() {
            return Err(IpcError::PeerClosed);
        }
        let mut peer_queue = peer_buffer.queue.write();
        let became_readable = peer_queue.is_empty();
        peer_queue.push_handle(object, metadata)?;
        drop(peer_queue);
        drop(peer_buffer);

        // Readiness is level-triggered by the queue state. Wake only on the
        // empty-to-nonempty edge so stale Waker credits cannot accumulate.
        // Read waiters are non-exclusive: wake all of them so a waiter that
        // loses userspace's read arbitration cannot strand the actual reader.
        if became_readable {
            peer.handle_waker.wake_one();
            peer.read_waker.wake_all();
        }

        Ok(())
    }

    /// Send one ordered handle-and-data record.
    ///
    /// The record occupies one segment in the same receive queue as ordinary
    /// byte writes and handle-only transfers. This preserves causal ordering
    /// across all three operation types as well as the record boundary.
    ///
    /// # Arguments
    ///
    /// * `object` - Duplicated kernel object transferred with the record
    /// * `metadata` - Exact handle-scoped metadata for the receiver
    /// * `data` - Complete record payload
    ///
    /// # Returns
    ///
    /// `Ok(())` when the complete record is queued. Oversized records and full
    /// queues return an IPC error without queueing a handle or any payload bytes.
    pub fn send_handle_and_data(
        &self,
        object: KernelObject,
        metadata: HandleMetadata,
        data: &[u8],
    ) -> Result<(), crate::ipc::IpcError> {
        let handles = alloc::vec![(object, metadata)];
        self.send_handles_and_data(handles, data)
    }

    /// Send multiple ordered handles and one data record atomically.
    ///
    /// Earlier handles are queued as handle-only segments and the final handle
    /// carries the data record. All capacity checks complete before any segment
    /// is published, so receivers cannot observe a partial `SCM_RIGHTS` batch.
    ///
    /// # Arguments
    ///
    /// * `handles` - Duplicated kernel objects and their exact handle metadata,
    ///   in ancillary-data order.
    /// * `data` - Complete byte payload from the same send operation.
    ///
    /// # Returns
    ///
    /// `Ok(())` when the complete batch is queued, or an IPC error without
    /// queueing a partial batch.
    pub(crate) fn send_handles_and_data(
        &self,
        handles: Vec<(KernelObject, HandleMetadata)>,
        data: &[u8],
    ) -> Result<(), crate::ipc::IpcError> {
        if self.is_datagram() {
            return Err(crate::ipc::IpcError::InvalidState);
        }

        use crate::ipc::IpcError;

        localsocket_log!(
            "[LocalSocket] send_handles_and_data: self={:p}, handle_count={}, data_len={}",
            self as *const _,
            handles.len(),
            data.len()
        );

        // Verify socket is connected
        if *self.state.read() != SocketState::Connected {
            localsocket_log!("[LocalSocket] send_handles_and_data: not connected");
            return Err(IpcError::InvalidState);
        }

        let peer = self.upgrade_peer().ok_or(IpcError::PeerClosed)?;

        let peer_buffer = peer.read_buffer.read();
        if *peer_buffer.closed.read() {
            return Err(IpcError::PeerClosed);
        }
        let mut peer_queue = peer_buffer.queue.write();
        let became_readable = peer_queue.is_empty();
        peer_queue.push_handles_data(handles, data, Self::current_credentials(false))?;
        drop(peer_queue);
        drop(peer_buffer);

        // Wake after the complete record becomes the first readable item.
        if became_readable {
            peer.handle_waker.wake_one();
            peer.read_waker.wake_all();
        }

        Ok(())
    }

    /// Receive one ordered handle-and-data record.
    ///
    /// Returns both a handle and data in a single atomic operation.
    /// This is the counterpart to send_handle_and_data().
    ///
    /// # Arguments
    ///
    /// * `max_data_len` - Capacity of the destination buffer
    ///
    /// # Returns
    ///
    /// * `(KernelObject, HandleMetadata, Vec<u8>)` - Handle, metadata, and data on success
    /// * `IpcError::ChannelEmpty` - The queue is empty or another segment type is first
    /// * `IpcError::BufferTooSmall` - The first record does not fit and remains queued
    pub fn recv_handle_and_data(
        &self,
        max_data_len: usize,
    ) -> Result<(KernelObject, HandleMetadata, Vec<u8>), crate::ipc::IpcError> {
        if self.is_datagram() {
            return Err(crate::ipc::IpcError::InvalidState);
        }

        use crate::ipc::IpcError;

        localsocket_log!(
            "[LocalSocket] recv_handle_and_data: self={:p}, max_data_len={}",
            self as *const _,
            max_data_len
        );

        // Verify socket is connected
        if *self.state.read() != SocketState::Connected {
            localsocket_log!("[LocalSocket] recv_handle_and_data: not connected");
            return Err(IpcError::InvalidState);
        }

        let read_buffer = self.read_buffer.read();
        let result = read_buffer.queue.write().pop_handle_data(max_data_len);
        drop(read_buffer);
        result
    }

    pub(crate) fn recv_handles_and_data_batch(
        &self,
        max_data_len: usize,
        max_handles: usize,
    ) -> Result<(Vec<(KernelObject, HandleMetadata)>, Vec<u8>), crate::ipc::IpcError> {
        self.recv_handles_and_data_batch_with_sender(max_data_len, max_handles)
            .map(|(handles, data, _)| (handles, data))
    }

    pub(crate) fn recv_handles_and_data_batch_with_sender(
        &self,
        max_data_len: usize,
        max_handles: usize,
    ) -> Result<
        (
            Vec<(KernelObject, HandleMetadata)>,
            Vec<u8>,
            SocketCredentials,
        ),
        crate::ipc::IpcError,
    > {
        if self.is_datagram() {
            return Err(crate::ipc::IpcError::InvalidState);
        }

        use crate::ipc::IpcError;

        if *self.state.read() != SocketState::Connected {
            return Err(IpcError::InvalidState);
        }
        self.read_buffer
            .read()
            .queue
            .write()
            .pop_handles_data_batch(max_data_len, max_handles)
    }

    /// Receive a KernelObject handle and its metadata from this socket (non-blocking).
    ///
    /// # Returns
    ///
    /// The transferred object and exact handle metadata, or an IPC error.
    pub fn recv_handle(&self) -> Result<(KernelObject, HandleMetadata), crate::ipc::IpcError> {
        if self.is_datagram() {
            return Err(crate::ipc::IpcError::InvalidState);
        }

        use crate::ipc::IpcError;

        // Verify socket is connected
        if *self.state.read() != SocketState::Connected {
            return Err(IpcError::InvalidState);
        }

        let read_buffer = self.read_buffer.read();
        let result = read_buffer
            .queue
            .write()
            .pop_handle()
            .ok_or(IpcError::ChannelEmpty);
        drop(read_buffer);
        result
    }

    /// Accept a connection with blocking behavior
    ///
    /// This method blocks the calling task until a connection is available in the backlog.
    /// It uses the waker mechanism to properly suspend and wake the task.
    ///
    /// # Arguments
    ///
    /// * `task_id` - ID of the task calling accept
    /// * `trapframe` - Trapframe for scheduler context switching
    ///
    /// # Returns
    ///
    /// Arc to the accepted socket connection
    pub fn accept_blocking(
        &self,
        task_id: usize,
        trapframe: &mut crate::arch::Trapframe,
    ) -> Result<Arc<dyn SocketObject>, SocketError> {
        let deadline = Self::timeout_deadline(self.read_timeout_ns());
        let state = self.state.read();
        if *state != SocketState::Listening {
            return Err(SocketError::NotListening);
        }
        drop(state);

        // Try to get a pending connection from backlog
        loop {
            {
                let mut backlog = self.backlog.write();
                if let Some(client_socket) = backlog.pop() {
                    return Ok(client_socket);
                }
            } // Release backlog lock

            if *self.state.read() != SocketState::Listening {
                return Err(SocketError::NotListening);
            }

            // No connection available, block the task
            match self.accept_waker.wait_with_condition(
                task_id,
                trapframe,
                Self::remaining_timeout_ns(deadline),
                0,
                || *self.state.read() != SocketState::Listening || !self.backlog.read().is_empty(),
            ) {
                WaitResult::Interrupted => return Err(SocketError::Interrupted),
                WaitResult::TimedOut => return Err(SocketError::TimedOut),
                WaitResult::Woken => {}
            }

            // When we reach here, task has been woken up
            // Check again if there's a connection
        }
    }

    /// Create a connected socket pair (for internal use)
    ///
    /// This creates two connected sockets, useful for accept() implementation.
    ///
    /// # Arguments
    ///
    /// * `local_addr` - Local address for the first socket
    /// * `peer_addr` - Peer address for the second socket
    ///
    /// # Returns
    ///
    /// A tuple of (local_socket, peer_socket) that are connected
    #[cfg(test)]
    pub fn create_connected_pair(local_addr: String, peer_addr: String) -> (Arc<Self>, Arc<Self>) {
        Self::create_connected_pair_with_type(SocketType::Stream, local_addr, peer_addr)
    }

    /// Create a connected pair with the requested socket type.
    #[cfg(test)]
    pub fn create_connected_pair_with_type(
        socket_type: SocketType,
        local_addr: String,
        peer_addr: String,
    ) -> (Arc<Self>, Arc<Self>) {
        Self::pair_labeled(socket_type, local_addr, peer_addr, None)
    }
    pub fn try_create_connected_pair_with_type(
        socket_type: SocketType,
        local_addr: String,
        peer_addr: String,
    ) -> Result<(Arc<Self>, Arc<Self>), SocketError> {
        let label =
            crate::shield::socket::current_label().map_err(|_| SocketError::PermissionDenied)?;
        Ok(Self::pair_labeled(
            socket_type,
            local_addr,
            peer_addr,
            label,
        ))
    }
    fn pair_labeled(
        socket_type: SocketType,
        local_addr: String,
        peer_addr: String,
        label: Option<crate::shield::Subject>,
    ) -> (Arc<Self>, Arc<Self>) {
        let label = label.map(crate::shield::socket::Label::from_subject);
        let owner = Self::current_credentials(true);
        // Create shared buffers for bidirectional communication
        let local_read_buffer = SocketBuffer::new();
        let peer_read_buffer = SocketBuffer::new();

        // Create local socket (server side)
        // It reads from local_read_buffer, writes to peer_read_buffer
        let local_socket = Arc::new(Self {
            socket_type,
            datagrams: datagram::Inbox::new(),
            protocol: SocketProtocol::Default,
            state: IrqRwSpinLock::new(SocketState::Connected),
            local_addr: IrqRwSpinLock::new(Some(local_addr.clone())),
            peer_addr: IrqRwSpinLock::new(Some(peer_addr.clone())),
            security_label: label.clone(),
            name_network: IrqRwSpinLock::new(None),
            peer_security_label: IrqRwSpinLock::new(label.clone()),
            owner_credentials: IrqRwSpinLock::new(Some(owner.clone())),
            peer_credentials: IrqRwSpinLock::new(Some(owner.clone())),
            read_buffer: IrqRwSpinLock::new(local_read_buffer.clone()),
            peer_read_buffer: IrqRwSpinLock::new(Some(peer_read_buffer.clone())),
            peer_socket: IrqRwSpinLock::new(None),
            backlog: IrqRwSpinLock::new(Vec::new()),
            max_backlog: IrqRwSpinLock::new(0),
            accept_waker: Waker::new_interruptible("socket_accept"),
            read_waker: Waker::new_interruptible("socket_read"),
            handle_waker: Waker::new_interruptible("socket_handle"),
            write_waker: Waker::new_interruptible("socket_write"),
            self_weak: IrqRwSpinLock::new(Weak::new()),
            nonblocking: IrqRwSpinLock::new(false),
            read_timeout_ms: IrqRwSpinLock::new(0),
            write_timeout_ms: IrqRwSpinLock::new(0),
            passcred: IrqRwSpinLock::new(false),
        });

        // Create peer socket (client side)
        // It reads from peer_read_buffer, writes to local_read_buffer
        let peer_socket = Arc::new(Self {
            socket_type,
            datagrams: datagram::Inbox::new(),
            protocol: SocketProtocol::Default,
            state: IrqRwSpinLock::new(SocketState::Connected),
            local_addr: IrqRwSpinLock::new(Some(peer_addr)),
            peer_addr: IrqRwSpinLock::new(Some(local_addr)),
            security_label: label.clone(),
            name_network: IrqRwSpinLock::new(None),
            peer_security_label: IrqRwSpinLock::new(label.clone()),
            owner_credentials: IrqRwSpinLock::new(Some(owner.clone())),
            peer_credentials: IrqRwSpinLock::new(Some(owner.clone())),
            read_buffer: IrqRwSpinLock::new(peer_read_buffer.clone()),
            peer_read_buffer: IrqRwSpinLock::new(Some(local_read_buffer.clone())),
            peer_socket: IrqRwSpinLock::new(None),
            backlog: IrqRwSpinLock::new(Vec::new()),
            max_backlog: IrqRwSpinLock::new(0),
            accept_waker: Waker::new_interruptible("socket_accept"),
            read_waker: Waker::new_interruptible("socket_read"),
            handle_waker: Waker::new_interruptible("socket_handle"),
            write_waker: Waker::new_interruptible("socket_write"),
            self_weak: IrqRwSpinLock::new(Weak::new()),
            nonblocking: IrqRwSpinLock::new(false),
            read_timeout_ms: IrqRwSpinLock::new(0),
            write_timeout_ms: IrqRwSpinLock::new(0),
            passcred: IrqRwSpinLock::new(false),
        });

        Self::init_self_weak(&local_socket);
        Self::init_self_weak(&peer_socket);

        // Set peer references
        *local_socket.peer_socket.write() = Some(Arc::downgrade(&peer_socket));
        *peer_socket.peer_socket.write() = Some(Arc::downgrade(&local_socket));
        if socket_type == SocketType::Datagram {
            *local_socket.local_addr.write() = None;
            *local_socket.peer_addr.write() = None;
            *peer_socket.local_addr.write() = None;
            *peer_socket.peer_addr.write() = None;
            local_socket
                .datagrams
                .watch(&peer_socket)
                .expect("fresh datagram inbox");
            peer_socket
                .datagrams
                .watch(&local_socket)
                .expect("fresh datagram inbox");
        }

        (local_socket, peer_socket)
    }

    /// Blocking handle receive operation
    ///
    /// This method blocks while the ordered receive queue is empty. It returns
    /// `ChannelEmpty` when a byte or handle-and-data segment is first so the
    /// caller cannot skip that segment.
    pub fn recv_handle_blocking(
        &self,
        task_id: usize,
        trapframe: &mut crate::arch::Trapframe,
    ) -> Result<(KernelObject, HandleMetadata), crate::ipc::IpcError> {
        use crate::ipc::IpcError;
        let deadline = Self::timeout_deadline(self.read_timeout_ns());

        loop {
            // Verify socket is connected
            {
                let state = self.state.read();
                if *state != SocketState::Connected {
                    return Err(IpcError::InvalidState);
                }
            }

            // Fast path: a handle-only segment is first in receive order.
            {
                let read_buffer = self.read_buffer.read();
                let mut queue = read_buffer.queue.write();
                if let Some(obj) = queue.pop_handle() {
                    return Ok(obj);
                }
                if !queue.is_empty() {
                    return Err(IpcError::ChannelEmpty);
                }
            }
            self.wait_for_segment(task_id, trapframe, deadline)?;
        }
    }

    /// Receive one handle-and-data record, waiting while nothing is queued.
    ///
    /// A server that accepts a connection may read before its client has
    /// sent; an empty queue is not an error then. Another segment type first
    /// still returns `ChannelEmpty` without skipping it.
    ///
    /// # Arguments
    ///
    /// * `max_data_len` - Capacity of the destination buffer
    /// * `task_id` - The receiving task, which may block
    /// * `trapframe` - Its trap frame, for an interruptible wait
    ///
    /// # Returns
    ///
    /// The record as [`Self::recv_handle_and_data`] returns it, or
    /// `PeerClosed` once the peer is gone with nothing queued.
    pub fn recv_handle_and_data_blocking(
        &self,
        max_data_len: usize,
        task_id: usize,
        trapframe: &mut crate::arch::Trapframe,
    ) -> Result<(KernelObject, HandleMetadata, Vec<u8>), crate::ipc::IpcError> {
        use crate::ipc::IpcError;
        let deadline = Self::timeout_deadline(self.read_timeout_ns());
        loop {
            if *self.state.read() != SocketState::Connected {
                return Err(IpcError::InvalidState);
            }
            {
                let read_buffer = self.read_buffer.read();
                let mut queue = read_buffer.queue.write();
                if !queue.is_empty() {
                    return queue.pop_handle_data(max_data_len);
                }
            }
            self.wait_for_segment(task_id, trapframe, deadline)?;
        }
    }

    /// Wait for a segment to arrive on an empty receive queue, failing with
    /// `PeerClosed` if none can come.
    fn wait_for_segment(
        &self,
        task_id: usize,
        trapframe: &mut crate::arch::Trapframe,
        deadline: Option<u64>,
    ) -> Result<(), crate::ipc::IpcError> {
        use crate::ipc::IpcError;
        // If peer has shut down (or been dropped), don't block forever.
        // We reuse the same conditions as read_blocking() uses for EOF.
        {
            let peer_weak_opt = self.peer_socket.read();
            if let Some(peer_weak) = peer_weak_opt.as_ref() {
                if let Some(peer) = peer_weak.upgrade() {
                    let peer_state = peer.state.read();
                    if *peer_state == SocketState::Closed {
                        return Err(IpcError::PeerClosed);
                    }
                } else {
                    return Err(IpcError::PeerClosed);
                }
            } else {
                return Err(IpcError::PeerClosed);
            }
        }

        // If peer performed shutdown(), our read buffer is marked closed.
        if *self.read_buffer.read().closed.read() {
            return Err(IpcError::PeerClosed);
        }

        // Nothing queued yet: block the task.
        match self.handle_waker.wait_with_condition(
            task_id,
            trapframe,
            Self::remaining_timeout_ns(deadline),
            0,
            || self.receive_can_progress(),
        ) {
            WaitResult::Interrupted => Err(StreamError::Interrupted.into()),
            WaitResult::TimedOut => Err(IpcError::ChannelEmpty),
            WaitResult::Woken => Ok(()),
        }
    }
}

impl LocalSocket {
    // A readiness notification is only an edge, and another poll/read waiter
    // can consume its pending credit. Recheck queue/EOF after registering the
    // waiter so a queued Wine server reply cannot be stranded without a wake.
    fn receive_can_progress(&self) -> bool {
        if *self.state.read() != SocketState::Connected {
            return true;
        }
        {
            let buffer = self.read_buffer.read();
            if !buffer.queue.read().is_empty() || *buffer.closed.read() {
                return true;
            }
        }
        self.upgrade_peer()
            .is_none_or(|peer| *peer.state.read() == SocketState::Closed)
    }

    fn send_can_progress(&self) -> bool {
        if *self.state.read() != SocketState::Connected || self.upgrade_peer().is_none() {
            return true;
        }
        let buffer = self.peer_read_buffer.read();
        buffer.as_ref().is_none_or(|buffer| {
            *buffer.closed.read() || buffer.queue.read().stream_bytes < MAX_STREAM_BUFFER_SIZE
        })
    }

    /// Copy the next record's prefix without consuming bytes or handles, and
    /// return its full payload length even when `output` is empty.
    pub fn peek_record(&self, output: &mut [u8]) -> Result<usize, SocketError> {
        let deadline = Self::timeout_deadline(self.read_timeout_ns());
        loop {
            if let Some(len) = self.read_buffer.read().queue.read().peek_record(output) {
                return Ok(len);
            }
            let state = *self.state.read();
            if state == SocketState::Closed || *self.read_buffer.read().closed.read() {
                return Ok(0);
            }
            if state != SocketState::Connected {
                return Err(SocketError::NotConnected);
            }
            if self
                .upgrade_peer()
                .is_none_or(|peer| *peer.state.read() == SocketState::Closed)
            {
                return Ok(0);
            }
            if *self.nonblocking.read() {
                return Err(SocketError::WouldBlock);
            }
            let task = crate::task::mytask().ok_or(SocketError::WouldBlock)?;
            match self.read_waker.wait_with_condition(
                task.get_id(),
                task.get_trapframe(),
                Self::remaining_timeout_ns(deadline),
                0,
                || self.receive_can_progress() || *self.nonblocking.read(),
            ) {
                WaitResult::Interrupted => return Err(SocketError::Interrupted),
                WaitResult::TimedOut => return Err(SocketError::TimedOut),
                WaitResult::Woken => {}
            }
        }
    }

    /// Read bytes together with the process that wrote the first byte.
    pub fn read_with_sender(
        &self,
        buffer: &mut [u8],
    ) -> Result<(usize, SocketCredentials), StreamError> {
        let deadline = Self::timeout_deadline(self.read_timeout_ns());
        self.read_with_sender_until(buffer, deadline)
    }

    /// Capture the receive deadline before a multi-step socket operation.
    pub(crate) fn read_deadline(&self) -> Option<u64> {
        Self::timeout_deadline(self.read_timeout_ns())
    }

    /// Read using a deadline captured by an earlier receive step.
    pub(crate) fn read_with_sender_until(
        &self,
        buffer: &mut [u8],
        deadline: Option<u64>,
    ) -> Result<(usize, SocketCredentials), StreamError> {
        use crate::task::mytask;
        if self.is_datagram() {
            let message = self
                .receive_datagram(false, false)
                .map_err(|error| match error {
                    SocketError::WouldBlock => StreamError::WouldBlock,
                    SocketError::TimedOut => StreamError::TimedOut,
                    SocketError::Interrupted => StreamError::Interrupted,
                    _ => StreamError::InvalidArgument,
                })?;
            let n = buffer.len().min(message.data.len());
            buffer[..n].copy_from_slice(&message.data[..n]);
            return Ok((n, message.sender));
        }
        if buffer.is_empty() {
            return Ok((0, SocketCredentials::unknown()));
        }

        loop {
            let (bytes_to_read, blocked_by_ordered_segment, freed_full_buffer) = {
                let read_buf_arc = self.read_buffer.read();
                let mut queue = read_buf_arc.queue.write();
                let was_full = queue.stream_bytes == MAX_STREAM_BUFFER_SIZE;
                let bytes_to_read = queue.read_bytes(buffer);
                let blocked_by_ordered_segment = bytes_to_read.is_none() && !queue.is_empty();
                let freed_full_buffer =
                    was_full && matches!(bytes_to_read, Some((bytes, _)) if bytes > 0);
                (bytes_to_read, blocked_by_ordered_segment, freed_full_buffer)
            };

            if let Some(bytes_to_read) = bytes_to_read {
                // Writers wait only while the byte queue is full. Wake them on
                // the full-to-not-full transition, not after every read, so the
                // Waker cannot collect stale readiness credits.
                if freed_full_buffer {
                    self.wake_peer_writer();
                }
                return Ok(bytes_to_read);
            }

            // A different ordered segment is first. Let the protocol
            // dispatcher select recv_handle/recv_handle_and_data instead.
            if blocked_by_ordered_segment {
                return Err(StreamError::WouldBlock);
            }

            {
                let read_buf_arc = self.read_buffer.read();

                // EOF is a completed read condition, including on a
                // non-blocking socket.
                let my_state = *self.state.read();
                if my_state == SocketState::Closed {
                    return Ok((0, SocketCredentials::unknown()));
                }
                if my_state != SocketState::Connected {
                    return Err(StreamError::InvalidArgument);
                }

                if my_state == SocketState::Connected {
                    let peer_closed = match self.peer_socket.read().as_ref() {
                        Some(peer_weak) => match peer_weak.upgrade() {
                            Some(peer) => *peer.state.read() == SocketState::Closed,
                            None => true,
                        },
                        None => true,
                    };
                    if peer_closed {
                        return Ok((0, SocketCredentials::unknown()));
                    }
                }

                if *read_buf_arc.closed.read() {
                    return Ok((0, SocketCredentials::unknown()));
                }
            }

            if *self.nonblocking.read() {
                return Err(StreamError::WouldBlock);
            }

            if let Some(task) = mytask() {
                match self.read_waker.wait_with_condition(
                    task.get_id(),
                    task.get_trapframe(),
                    Self::remaining_timeout_ns(deadline),
                    0,
                    || self.receive_can_progress() || *self.nonblocking.read(),
                ) {
                    WaitResult::Interrupted => return Err(StreamError::Interrupted),
                    WaitResult::TimedOut => return Err(StreamError::TimedOut),
                    WaitResult::Woken => {}
                }
            } else {
                return Err(StreamError::WouldBlock);
            }
        }
    }
}

impl StreamOps for LocalSocket {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        self.read_with_sender(buffer).map(|(count, _)| count)
    }

    fn write(&self, data: &[u8]) -> Result<usize, StreamError> {
        use crate::task::mytask;
        if self.is_datagram() {
            return self
                .send_datagram(
                    data.to_vec(),
                    Vec::new(),
                    &SocketAddress::Unspecified,
                    false,
                )
                .map_err(|error| match error {
                    SocketError::WouldBlock => StreamError::WouldBlock,
                    SocketError::TimedOut => StreamError::TimedOut,
                    SocketError::Interrupted => StreamError::Interrupted,
                    _ => StreamError::InvalidArgument,
                });
        }
        if data.is_empty() {
            return Ok(0);
        }
        let deadline = Self::timeout_deadline(self.write_timeout_ns());

        loop {
            if *self.state.read() == SocketState::Closed {
                return Err(StreamError::Closed);
            }

            let peer = self.upgrade_peer().ok_or(StreamError::Closed)?;
            let peer_buffer = self
                .peer_read_buffer
                .read()
                .as_ref()
                .cloned()
                .ok_or(StreamError::Closed)?;
            if *peer_buffer.closed.read() {
                return Err(StreamError::Closed);
            }

            let (bytes_written, became_readable) = {
                let mut peer_queue = peer_buffer.queue.write();
                let available = MAX_STREAM_BUFFER_SIZE.saturating_sub(peer_queue.stream_bytes);
                if available == 0 {
                    (0, false)
                } else {
                    let bytes_written = available.min(data.len());
                    let became_readable = peer_queue.is_empty();
                    peer_queue.push_bytes(
                        &data[..bytes_written],
                        Self::current_credentials(false),
                        self.socket_type == SocketType::Stream,
                    )?;
                    (bytes_written, became_readable)
                }
            };

            if bytes_written > 0 {
                // Queue state carries level readiness. Only publish the
                // empty-to-nonempty transition to avoid stale wake credits.
                // All poll/read waiters must recheck the level condition;
                // waking just one can select a non-reading toolkit thread and
                // leave the designated reader asleep indefinitely.
                if became_readable {
                    peer.read_waker.wake_all();
                }
                return Ok(bytes_written);
            }

            // Do not retain an Arc to the peer while sleeping. The last
            // peer handle must be able to run Drop and wake this writer.
            drop(peer_buffer);
            drop(peer);

            if *self.nonblocking.read() {
                return Err(StreamError::WouldBlock);
            }

            if let Some(task) = mytask() {
                match self.write_waker.wait_with_condition(
                    task.get_id(),
                    task.get_trapframe(),
                    Self::remaining_timeout_ns(deadline),
                    0,
                    || self.send_can_progress() || *self.nonblocking.read(),
                ) {
                    WaitResult::Interrupted => return Err(StreamError::Interrupted),
                    WaitResult::TimedOut => return Err(StreamError::TimedOut),
                    WaitResult::Woken => {}
                }
            } else {
                return Err(StreamError::WouldBlock);
            }
        }
    }
}

impl StreamIpcOps for LocalSocket {
    fn is_connected(&self) -> bool {
        *self.state.read() == SocketState::Connected
    }

    fn peer_count(&self) -> usize {
        if StreamIpcOps::is_connected(self) {
            1
        } else {
            0
        }
    }

    fn description(&self) -> String {
        let local = self.local_addr.read();
        let peer = self.peer_addr.read();
        format!("LocalSocket[{:?} -> {:?}]", local.as_ref(), peer.as_ref())
    }
}

impl LocalSocket {
    /// Apply idempotent endpoint-close side effects.
    ///
    /// This path is used both by `Drop` and by final handle-table cleanup. The
    /// latter must not wait for transient `Arc` clones retained by an abandoned
    /// blocking syscall stack.
    fn close_internal(&self) {
        if self.is_datagram() {
            if let Some(path) = self.local_addr.read().as_ref() {
                NetworkManager::get_manager().release_local_name(path, self);
            }
            *self.state.write() = SocketState::Closed;
            self.datagrams.close();
            if let Some(peer) = self.upgrade_peer() {
                peer.datagrams.event.wake_all();
            }
            NetworkManager::get_manager().remove_socket_by_ptr(self as *const Self as usize);
            return;
        }
        let state = *self.state.read();

        if matches!(state, SocketState::Bound | SocketState::Listening)
            && let Some(path) = self.local_addr.read().as_ref()
            && !path.is_empty()
        {
            NetworkManager::get_manager().release_local_name(path, self);
        }

        // Publish closure before waking either endpoint.
        *self.state.write() = SocketState::Closed;

        // Never acquire locks inside the peer while retaining one of this
        // endpoint's peer-reference locks. Concurrent endpoint teardown on
        // different CPUs otherwise forms A.peer_socket -> B.peer_socket and
        // B.peer_socket -> A.peer_socket lock inversion.
        let own_read_buffer = self.read_buffer.read().clone();
        let peer_read_buffer = self.peer_read_buffer.write().take();
        let peer = self
            .peer_socket
            .write()
            .take()
            .and_then(|peer| peer.upgrade());

        // The peer writes into our read buffer, while we write into the
        // peer read buffer. Closing both shared buffers communicates EOF
        // and broken-pipe state without mutating the peer's link fields.
        *own_read_buffer.closed.write() = true;
        if let Some(peer_read_buffer) = peer_read_buffer.as_ref() {
            *peer_read_buffer.closed.write() = true;
        }

        if let Some(peer) = peer {
            peer.read_waker.wake_all();
            peer.handle_waker.wake_all();
            peer.write_waker.wake_all();
        }

        self.accept_waker.wake_all();
        self.read_waker.wake_all();
        self.handle_waker.wake_all();
        self.write_waker.wake_all();

        NetworkManager::get_manager().remove_socket_by_ptr(self as *const Self as usize);
    }
}

impl Drop for LocalSocket {
    fn drop(&mut self) {
        self.close_internal();
    }
}

impl SocketControl for LocalSocket {
    fn bind(&self, address: &SocketAddress) -> Result<(), SocketError> {
        // Check socket is unconnected
        let mut state = self.state.write();
        if *state != SocketState::Unconnected {
            return Err(SocketError::AlreadyConnected);
        }

        // Extract registry name from address.
        let name = match address {
            SocketAddress::Local(addr) => local_socket_registry_name(addr),
            _ => return Err(SocketError::InvalidAddress),
        };

        // Update state
        // Note: NetworkManager registration is done by the syscall layer
        // to ensure the same Arc<Self> is registered that's in the handle table
        *self.local_addr.write() = Some(name);
        *state = SocketState::Bound;

        Ok(())
    }

    fn listen(&self, backlog: usize) -> Result<(), SocketError> {
        if self.is_datagram() {
            return Err(SocketError::NotSupported);
        }
        let mut state = self.state.write();
        if !matches!(*state, SocketState::Bound | SocketState::Listening) {
            return Err(SocketError::InvalidOperation);
        }

        // Some Linux applications pass backlog=0 and still expect at least one
        // pending connection to be accepted. Keep the internal queue usable.
        *self.max_backlog.write() = backlog.max(1);
        *self.owner_credentials.write() = Some(Self::current_credentials(true));
        *state = SocketState::Listening;

        Ok(())
    }

    fn accept(&self) -> Result<Arc<dyn SocketObject>, SocketError> {
        let state = self.state.read();
        if *state != SocketState::Listening {
            return Err(SocketError::NotListening);
        }
        drop(state);

        // Try to get a pending connection from backlog
        let mut backlog = self.backlog.write();
        if let Some(client_socket) = backlog.pop() {
            Ok(client_socket)
        } else {
            Err(SocketError::WouldBlock)
        }
    }

    fn connect(&self, address: &SocketAddress) -> Result<(), SocketError> {
        if self.is_datagram() {
            return self.connect_datagram(address);
        }
        // Validate current state
        let state = self.state.read();
        if *state != SocketState::Unconnected {
            return Err(SocketError::AlreadyConnected);
        }
        drop(state);

        let address = match address {
            SocketAddress::Local(addr) => addr,
            _ => return Err(SocketError::InvalidAddress),
        };

        // A pathname resolves in the connecting task's filesystem view.
        let manager = NetworkManager::get_manager();
        let server_socket = manager.lookup_local_socket(address)?;
        let name = local_socket_registry_name(address);

        // Check server is listening
        if server_socket.state() != SocketState::Listening {
            return Err(SocketError::ConnectionRefused);
        }

        let server_local = match Self::from_socket_object(server_socket.as_ref()) {
            Some(socket) => socket,
            None => return Err(SocketError::InvalidOperation),
        };
        crate::shield::authorization::connect(
            crate::shield::authorization::Target::LocalEndpoint(
                server_local.security_label().as_ref(),
            ),
        )?;
        let client_credentials = Self::current_credentials(true);
        let server_credentials = server_local.owner_credentials.read().clone();

        // We need to create a proper Arc to self to be able to store a Weak reference in the peer
        // Since we're in &self, we don't have access to the Arc. We'll need to store the
        // connection information and let the server-side socket refer back through handle table.

        // Instead, we'll use a different approach: create shared buffers and update both sockets
        let local_addr = format!("anon-{}", self as *const _ as usize);

        // Create shared buffers for bidirectional communication
        let client_read_buffer = SocketBuffer::new();
        let server_read_buffer = SocketBuffer::new();

        // Create server-side connection socket that will be added to backlog
        let server_conn = Arc::new(Self {
            socket_type: server_local.socket_type,
            datagrams: datagram::Inbox::new(),
            protocol: SocketProtocol::Default,
            state: IrqRwSpinLock::new(SocketState::Connected),
            local_addr: IrqRwSpinLock::new(Some(name.clone())),
            peer_addr: IrqRwSpinLock::new(Some(local_addr.clone())),
            security_label: server_local.security_label.clone(),
            name_network: IrqRwSpinLock::new(None),
            peer_security_label: IrqRwSpinLock::new(self.security_label.clone()),
            owner_credentials: IrqRwSpinLock::new(server_credentials.clone()),
            peer_credentials: IrqRwSpinLock::new(Some(client_credentials.clone())),
            read_buffer: IrqRwSpinLock::new(server_read_buffer.clone()),
            peer_read_buffer: IrqRwSpinLock::new(Some(client_read_buffer.clone())),
            peer_socket: IrqRwSpinLock::new(None), // Will be set below
            backlog: IrqRwSpinLock::new(Vec::new()),
            max_backlog: IrqRwSpinLock::new(0),
            accept_waker: Waker::new_interruptible("socket_accept"),
            read_waker: Waker::new_interruptible("socket_read"),
            handle_waker: Waker::new_interruptible("socket_handle"),
            write_waker: Waker::new_interruptible("socket_write"),
            self_weak: IrqRwSpinLock::new(Weak::new()),
            nonblocking: IrqRwSpinLock::new(false),
            read_timeout_ms: IrqRwSpinLock::new(*server_local.read_timeout_ms.read()),
            write_timeout_ms: IrqRwSpinLock::new(*server_local.write_timeout_ms.read()),
            passcred: IrqRwSpinLock::new(server_local.passcred()),
        });

        Self::init_self_weak(&server_conn);

        // Update self (client socket) to use the shared buffers
        *self.read_buffer.write() = client_read_buffer.clone();
        *self.peer_read_buffer.write() = Some(server_read_buffer.clone());
        *self.local_addr.write() = Some(local_addr);
        *self.peer_addr.write() = Some(name.clone());
        *self.owner_credentials.write() = Some(client_credentials);
        *self.peer_credentials.write() = server_credentials;
        *self.peer_security_label.write() = server_local.security_label.clone();
        *self.state.write() = SocketState::Connected;

        // Set peer_socket references - IMPORTANT for shutdown()
        // Client (self) points to server_conn
        *self.peer_socket.write() = Some(Arc::downgrade(&server_conn));

        // Server_conn needs to point back to client for handle transfer.
        // We keep a Weak<Self> initialized at creation time, so upgrade it here.
        let client_arc = self
            .self_weak
            .read()
            .upgrade()
            .ok_or(SocketError::InvalidOperation)?;
        *server_conn.peer_socket.write() = Some(Arc::downgrade(&client_arc));

        // Add server connection to server's backlog
        let mut server_backlog = server_local.backlog.write();
        let max_backlog = *server_local.max_backlog.read();

        if server_backlog.len() >= max_backlog {
            // Rollback state change - restore original empty buffer
            *self.read_buffer.write() = SocketBuffer::new();
            *self.state.write() = SocketState::Unconnected;
            *self.local_addr.write() = None;
            *self.peer_addr.write() = None;
            *self.peer_read_buffer.write() = None;
            *self.peer_socket.write() = None;
            *self.owner_credentials.write() = None;
            *self.peer_credentials.write() = None;
            *self.peer_security_label.write() = None;
            return Err(SocketError::ConnectionRefused);
        }
        server_backlog.push(server_conn);
        drop(server_backlog); // Release lock before waking

        // Wake up any task waiting in accept()
        server_local.accept_waker.wake_one();
        // A client registered before connect can now send without blocking.
        self.write_waker.wake_all();

        Ok(())
    }

    fn shutdown(&self, how: ShutdownHow) -> Result<(), SocketError> {
        if self.is_datagram() {
            return self.shutdown_datagram(how);
        }
        if *self.state.read() != SocketState::Connected {
            return Err(SocketError::NotConnected);
        }

        match how {
            ShutdownHow::Read => {
                let read_buffer = self.read_buffer.read().clone();
                *read_buffer.closed.write() = true;
                self.read_waker.wake_all();
                self.handle_waker.wake_all();
                if let Some(peer) = self.upgrade_peer() {
                    peer.write_waker.wake_all();
                }
                Ok(())
            }
            ShutdownHow::Write => {
                let peer_read_buffer = self.peer_read_buffer.read().as_ref().cloned();
                if let Some(peer_read_buffer) = peer_read_buffer {
                    *peer_read_buffer.closed.write() = true;
                }
                if let Some(peer) = self.upgrade_peer() {
                    peer.read_waker.wake_all();
                    peer.handle_waker.wake_all();
                }
                self.write_waker.wake_all();
                Ok(())
            }
            ShutdownHow::Both => {
                *self.state.write() = SocketState::Closed;

                let read_buffer = self.read_buffer.read().clone();
                *read_buffer.closed.write() = true;
                let peer_read_buffer = self.peer_read_buffer.read().as_ref().cloned();
                if let Some(peer_read_buffer) = peer_read_buffer {
                    *peer_read_buffer.closed.write() = true;
                }

                if let Some(peer) = self.upgrade_peer() {
                    peer.read_waker.wake_all();
                    peer.handle_waker.wake_all();
                    peer.write_waker.wake_all();
                }
                self.read_waker.wake_all();
                self.handle_waker.wake_all();
                self.write_waker.wake_all();
                Ok(())
            }
        }
    }

    fn is_connected(&self) -> bool {
        *self.state.read() == SocketState::Connected
    }

    fn state(&self) -> SocketState {
        *self.state.read()
    }

    fn getpeername(&self) -> Result<SocketAddress, SocketError> {
        let peer = self.peer_addr.read();
        match peer.as_ref() {
            Some(path) => Ok(SocketAddress::Local(
                local_socket_address_from_registry_name(path),
            )),
            None if self.is_datagram() && *self.state.read() == SocketState::Connected => {
                Ok(SocketAddress::Local(LocalSocketAddress::unnamed()))
            }
            None => Err(SocketError::NotConnected),
        }
    }

    fn getsockname(&self) -> Result<SocketAddress, SocketError> {
        let local = self.local_addr.read();
        match local.as_ref() {
            Some(path) => Ok(SocketAddress::Local(
                local_socket_address_from_registry_name(path),
            )),
            None if self.is_datagram() => Ok(SocketAddress::Local(LocalSocketAddress::unnamed())),
            None => Err(SocketError::InvalidOperation),
        }
    }
}

impl SocketObject for LocalSocket {
    fn close_handle(&self) {
        self.close_internal();
    }

    fn sendto(
        &self,
        data: &[u8],
        address: &SocketAddress,
        flags: u32,
    ) -> Result<usize, SocketError> {
        if self.is_datagram() {
            self.send_datagram(
                data.to_vec(),
                Vec::new(),
                address,
                flags & super::socket::message_flags::NONBLOCK != 0,
            )
        } else {
            self.write(data)
                .map_err(super::socket::stream_error_to_socket_error)
        }
    }
    fn recvfrom(
        &self,
        buffer: &mut [u8],
        flags: u32,
    ) -> Result<(usize, SocketAddress), SocketError> {
        if !self.is_datagram() {
            return self
                .read(buffer)
                .map(|n| (n, SocketAddress::Unspecified))
                .map_err(super::socket::stream_error_to_socket_error);
        }
        let message = self.receive_datagram(
            flags & super::socket::message_flags::PEEK != 0,
            flags & super::socket::message_flags::NONBLOCK != 0,
        )?;
        if message.end_of_input {
            return Ok((0, SocketAddress::Unspecified));
        }
        let n = buffer.len().min(message.data.len());
        buffer[..n].copy_from_slice(&message.data[..n]);
        let address = message
            .source
            .map(|name| SocketAddress::Local(local_socket_address_from_registry_name(&name)))
            .unwrap_or(SocketAddress::Local(LocalSocketAddress::unnamed()));
        Ok((
            if flags & super::socket::message_flags::FULL_LENGTH != 0 {
                message.data.len()
            } else {
                n
            },
            address,
        ))
    }
    fn socket_type(&self) -> SocketType {
        self.socket_type
    }

    fn socket_domain(&self) -> SocketDomain {
        SocketDomain::Local
    }

    fn socket_protocol(&self) -> SocketProtocol {
        self.protocol
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_selectable(&self) -> Option<&dyn Selectable> {
        Some(self)
    }

    fn as_control_ops(&self) -> Option<&dyn crate::object::capability::ControlOps> {
        Some(self)
    }
}

impl Selectable for LocalSocket {
    fn is_hung_up(&self) -> bool {
        // A datagram peer disappearing is not a stream hangup. For connected
        // streams/seqpackets, closure belongs to the logical peer handle, even
        // while temporary kernel Arc references keep its allocation alive.
        if self.is_datagram() {
            return false;
        }
        let state = *self.state.read();
        match state {
            SocketState::Closed => true,
            SocketState::Connected => self
                .upgrade_peer()
                .is_none_or(|peer| *peer.state.read() == SocketState::Closed),
            _ => false,
        }
    }
    fn current_ready(&self, interest: ReadyInterest) -> ReadySet {
        if self.is_datagram() {
            return self.datagram_ready(interest);
        }
        let mut ready = ReadySet::none();

        let state = *self.state.read();

        match state {
            SocketState::Listening => {
                // Listening sockets: readable when backlog has connections
                if interest.read {
                    let backlog = self.backlog.read();
                    ready.read = !backlog.is_empty();
                }
                // Listening sockets are always writable (not applicable)
                if interest.write {
                    ready.write = false;
                }
            }
            SocketState::Connected => {
                // EOF and failed writes complete immediately too; they must
                // wake pollers so the operation can report EOF/broken pipe.
                if interest.read {
                    ready.read = self.receive_can_progress();
                }
                if interest.write {
                    ready.write = self.send_can_progress();
                }
            }
            SocketState::Closed => {
                ready.read = interest.read;
                ready.write = interest.write;
            }
            _ => {
                // Unconnected/Bound/other: not ready
                ready.read = false;
                ready.write = false;
            }
        }

        ready
    }

    fn subscribe_readiness(
        &self,
        interest: ReadyInterest,
        waiter: &Arc<Waker>,
    ) -> Option<Vec<crate::sync::readiness::ReadinessRegistration>> {
        if self.is_datagram() {
            if interest.read || interest.write {
                return Some(alloc::vec![
                    self.datagrams.event.subscribe_readiness(waiter)
                ]);
            }
            return Some(Vec::new());
        }

        // Registrations outlive bind/listen/connect. Subscribe to the stable
        // sources rather than choosing one from the socket's current state.
        let mut registrations = Vec::new();
        if interest.read {
            registrations.push(self.accept_waker.subscribe_readiness(waiter));
            registrations.push(self.read_waker.subscribe_readiness(waiter));
        }
        if interest.write {
            registrations.push(self.write_waker.subscribe_readiness(waiter));
        }
        Some(registrations)
    }

    fn wait_until_ready(
        &self,
        interest: ReadyInterest,
        trapframe: &mut crate::arch::Trapframe,
        timeout_ticks: Option<u64>,
        min_wait_ticks: u64,
    ) -> SelectWaitOutcome {
        if self.is_datagram() {
            return self.wait_datagram(interest, trapframe, timeout_ticks, min_wait_ticks);
        }
        let current = self.current_ready(interest);
        if (interest.read && current.read) || (interest.write && current.write) {
            return SelectWaitOutcome::Ready;
        }

        let state = *self.state.read();

        let task_id = {
            use crate::arch::get_cpu;
            let cpu_id = get_cpu().get_cpuid();
            current_id(cpu_id).unwrap_or(0)
        };

        let waker = match state {
            SocketState::Listening if interest.read => &self.accept_waker,
            SocketState::Connected if interest.read => &self.read_waker,
            SocketState::Connected if interest.write => &self.write_waker,
            _ => return SelectWaitOutcome::Ready,
        };
        match waker.wait_with_condition(task_id, trapframe, timeout_ticks, min_wait_ticks, || {
            let ready = self.current_ready(interest);
            (interest.read && ready.read)
                || (interest.write && ready.write)
                || *self.state.read() != state
        }) {
            WaitResult::Interrupted => SelectWaitOutcome::Interrupted,
            WaitResult::TimedOut => SelectWaitOutcome::TimedOut,
            WaitResult::Woken => SelectWaitOutcome::Ready,
        }
    }

    fn set_nonblocking(&self, enabled: bool) {
        *self.nonblocking.write() = enabled;
        if self.is_datagram() {
            self.datagrams.event.wake_all();
            if let Some(peer) = self.upgrade_peer() {
                peer.datagrams.event.wake_all();
            }
        }
    }

    fn is_nonblocking(&self) -> bool {
        *self.nonblocking.read()
    }
}

impl ControlOps for LocalSocket {
    fn control(&self, command: u32, arg: usize) -> Result<i32, &'static str> {
        match command {
            scarlet_abi::SCTL_LOCAL_PEER_CREDENTIALS => {
                let peer = self.peer_credentials().ok_or("no connected peer")?;
                let task = crate::task::mytask().ok_or("no current task")?;
                let mut flags = 0u32;
                if peer.subject.is_some() {
                    flags |= scarlet_abi::LOCAL_PEER_CONFINED;
                }
                if peer.manages_devices {
                    flags |= scarlet_abi::LOCAL_PEER_MANAGE_DEVICES;
                }
                let mut output = [0; 8];
                output[..4].copy_from_slice(&peer.identity.principal.0.to_le_bytes());
                output[4..].copy_from_slice(&flags.to_le_bytes());
                crate::library::std::usercopy::copy_to_user(&task, arg, &output)
                    .map_err(|_| "invalid peer credential output")?;
                Ok(0)
            }
            crate::network::socket::socket_ctl::SCTL_SOCKET_SET_NONBLOCK => {
                let enabled = arg != 0;
                self.set_nonblocking(enabled);
                Ok(0)
            }
            crate::network::socket::socket_ctl::SCTL_SOCKET_GET_NONBLOCK => {
                let is_nonblocking = self.is_nonblocking();
                Ok(if is_nonblocking { 1 } else { 0 })
            }
            crate::network::socket::socket_ctl::SCTL_SOCKET_SET_READ_TIMEOUT_MS => {
                self.set_read_timeout_ms(arg)
                    .map_err(|_| "Invalid read timeout")?;
                Ok(0)
            }
            crate::network::socket::socket_ctl::SCTL_SOCKET_SET_WRITE_TIMEOUT_MS => {
                self.set_write_timeout_ms(arg)
                    .map_err(|_| "Invalid write timeout")?;
                Ok(0)
            }
            crate::network::socket::socket_ctl::SCTL_SOCKET_GET_READ_TIMEOUT_MS => {
                Ok(*self.read_timeout_ms.read() as i32)
            }
            crate::network::socket::socket_ctl::SCTL_SOCKET_GET_WRITE_TIMEOUT_MS => {
                Ok(*self.write_timeout_ms.read() as i32)
            }
            _ => {
                localsocket_log!("[LocalSocket::control] Unknown command");
                Err("Unknown control command")
            }
        }
    }

    fn supported_control_commands(&self) -> alloc::vec::Vec<(u32, &'static str)> {
        alloc::vec![
            (
                scarlet_abi::SCTL_LOCAL_PEER_CREDENTIALS,
                "Get local peer credentials"
            ),
            (
                crate::network::socket::socket_ctl::SCTL_SOCKET_SET_NONBLOCK,
                "Set non-blocking mode",
            ),
            (
                crate::network::socket::socket_ctl::SCTL_SOCKET_GET_NONBLOCK,
                "Get non-blocking mode",
            ),
            (
                crate::network::socket::socket_ctl::SCTL_SOCKET_SET_READ_TIMEOUT_MS,
                "Set read timeout",
            ),
            (
                crate::network::socket::socket_ctl::SCTL_SOCKET_SET_WRITE_TIMEOUT_MS,
                "Set write timeout",
            ),
            (
                crate::network::socket::socket_ctl::SCTL_SOCKET_GET_READ_TIMEOUT_MS,
                "Get read timeout",
            ),
            (
                crate::network::socket::socket_ctl::SCTL_SOCKET_GET_WRITE_TIMEOUT_MS,
                "Get write timeout",
            ),
        ]
    }
}

/// Socket factory function for local sockets
///
/// This function is registered with the NetworkManager to create
/// local domain sockets.
pub fn local_socket_factory(
    socket_type: SocketType,
    protocol: SocketProtocol,
) -> Result<Arc<dyn SocketObject>, SocketError> {
    let socket = Arc::new(LocalSocket::try_new(socket_type, protocol)?);
    LocalSocket::init_self_weak(&socket);
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use crate::object::capability::ControlOps;
    use core::sync::atomic::Ordering;

    #[test_case]
    fn listen_again_updates_backlog_and_preserves_pending_connections() {
        use crate::network::socket::{SocketControl, SocketObject};
        let socket =
            super::LocalSocket::new(super::SocketType::Stream, super::SocketProtocol::Default);
        *socket.state.write() = super::SocketState::Bound;
        assert!(socket.listen(3).is_ok());
        let queued = alloc::sync::Arc::new(super::LocalSocket::new(
            super::SocketType::Stream,
            super::SocketProtocol::Default,
        ));
        socket.backlog.write().push(queued.clone());
        assert!(socket.listen(10).is_ok());
        assert_eq!(*socket.max_backlog.read(), 10);
        assert_eq!(socket.backlog.read().len(), 1);
        assert_eq!(socket.accept().unwrap().state(), queued.state());
        assert!(socket.backlog.read().is_empty());
    }
    use super::*;

    #[test_case]
    fn queued_identity_preserves_reaped_pid_and_separates_identity_changes() {
        use crate::shield::identity::{ActiveIdentity, Group, Principal};
        let ns = crate::task::namespace::TaskNamespace::new_root("credential-snapshot".into());
        ns.register_mapping(7, 42);
        let first = SocketCredentials {
            manages_devices: false,
            subject: None,
            process_id: 42,
            namespace: Some(ns.clone()),
            local_id: 7,
            identity: ActiveIdentity {
                principal: Principal(12),
                group: Group(34),
            },
        };
        let mut second = first.clone();
        second.identity.principal = Principal(56);
        let mut queue = SocketQueue::new();
        queue.push_bytes(b"a", first, true).unwrap();
        queue.push_bytes(b"b", second, true).unwrap();
        ns.unregister_mapping_for_global(42);
        let mut output = [0; 2];
        let (len, a) = queue.read_bytes(&mut output).unwrap();
        assert_eq!(len, 1);
        assert_eq!(output[0], b'a');
        assert_eq!(a.pid_in(&ns), 7);
        assert_eq!(a.identity.principal, Principal(12));
        let (_, b) = queue.read_bytes(&mut output).unwrap();
        assert_eq!(output[0], b'b');
        assert_eq!(b.identity.principal, Principal(56));
        let unrelated = crate::task::namespace::TaskNamespace::new_root("other".into());
        assert_eq!(a.pid_in(&unrelated), 0);
    }

    #[test_case]
    fn seqpacket_peek_preserves_payload_handles_and_next_record() {
        use crate::ipc::SharedMemory;
        let (sender, receiver) = LocalSocket::create_connected_pair_with_type(
            SocketType::SeqPacket,
            "peek-sender".to_string(),
            "peek-receiver".to_string(),
        );
        receiver.set_nonblocking(true);
        assert!(matches!(
            receiver.peek_record(&mut []),
            Err(SocketError::WouldBlock)
        ));
        let memory = SharedMemory::new(4096, 0x3).unwrap();
        sender
            .send_handles_and_data(
                alloc::vec![(
                    KernelObject::from_shared_memory_object(Arc::new(memory)),
                    HandleMetadata::default(),
                )],
                b"packet",
            )
            .unwrap();
        sender.write(b"next").unwrap();
        assert_eq!(receiver.peek_record(&mut []).unwrap(), 6);
        let mut prefix = [0; 2];
        assert_eq!(receiver.peek_record(&mut prefix).unwrap(), 6);
        assert_eq!(&prefix, b"pa");
        let (handles, data) = receiver.recv_handles_and_data_batch(6, 1).unwrap();
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0].0.as_shared_memory().unwrap().size(), 4096);
        assert_eq!(data, b"packet");
        assert_eq!(receiver.peek_record(&mut []).unwrap(), 4);
        let mut next = [0; 4];
        assert_eq!(receiver.read(&mut next).unwrap(), 4);
        assert_eq!(&next, b"next");
        sender.close_handle();
        assert_eq!(receiver.peek_record(&mut []).unwrap(), 0);
    }

    #[test_case]
    fn readiness_registered_before_connection_tracks_all_stream_sources() {
        let socket = LocalSocket::new(SocketType::Stream, SocketProtocol::Default);
        let waiter = Arc::new(Waker::new_interruptible("local-state-readiness"));
        let registrations = socket
            .subscribe_readiness(ReadyInterest::rw(), &waiter)
            .unwrap();
        assert_eq!(registrations.len(), 3);
        assert!(registrations.iter().all(|r| r.generation() == 0));
        *socket.state.write() = SocketState::Listening;
        socket.accept_waker.wake_one();
        assert_eq!(registrations[0].generation(), 1);
        *socket.state.write() = SocketState::Connected;
        socket.read_waker.wake_all();
        socket.write_waker.wake_all();
        assert_eq!(registrations[1].generation(), 1);
        assert_eq!(registrations[2].generation(), 1);
    }

    #[test_case]
    fn test_socket_creation() {
        let socket = LocalSocket::new(SocketType::Stream, SocketProtocol::Default);
        assert_eq!(socket.state(), SocketState::Unconnected);
        assert_eq!(socket.socket_domain(), SocketDomain::Local);
    }

    #[test_case]
    fn test_socket_factory() {
        let socket = local_socket_factory(SocketType::Stream, SocketProtocol::Default).unwrap();
        assert_eq!(socket.socket_domain(), SocketDomain::Local);
        assert_eq!(socket.socket_type(), SocketType::Stream);
    }

    #[test_case]
    fn test_connected_pair() {
        let (sock1, sock2) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());
        assert_eq!(sock1.state(), SocketState::Connected);
        assert_eq!(sock2.state(), SocketState::Connected);
    }

    #[test_case]
    fn accepted_seqpacket_preserves_type_and_write_boundaries() {
        let listener =
            local_socket_factory(SocketType::SeqPacket, SocketProtocol::Default).unwrap();
        let abstract_name = format!(
            "seqpacket-accept-{}",
            listener.as_ref() as *const dyn SocketObject as *const () as usize
        );
        let name = format!("\0{}", abstract_name);
        let address =
            SocketAddress::Local(LocalSocketAddress::from_abstract(&abstract_name).unwrap());
        NetworkManager::get_manager()
            .register_named_socket(&name, Arc::clone(&listener))
            .unwrap();
        listener.bind(&address).unwrap();
        listener.listen(1).unwrap();
        use crate::network::socket::socket_ctl;
        let listener_control = listener.as_control_ops().unwrap();
        assert_eq!(
            listener_control.control(socket_ctl::SCTL_SOCKET_SET_READ_TIMEOUT_MS, 7),
            Ok(0)
        );
        assert_eq!(
            listener_control.control(socket_ctl::SCTL_SOCKET_SET_WRITE_TIMEOUT_MS, 9),
            Ok(0)
        );

        let client = local_socket_factory(SocketType::SeqPacket, SocketProtocol::Default).unwrap();
        client.connect(&address).unwrap();
        let accepted = listener.accept().unwrap();
        assert_eq!(accepted.socket_type(), SocketType::SeqPacket);
        let accepted_control = accepted.as_control_ops().unwrap();
        assert_eq!(
            accepted_control.control(socket_ctl::SCTL_SOCKET_GET_READ_TIMEOUT_MS, 0),
            Ok(7)
        );
        assert_eq!(
            accepted_control.control(socket_ctl::SCTL_SOCKET_GET_WRITE_TIMEOUT_MS, 0),
            Ok(9)
        );

        accepted.write(b"one").unwrap();
        accepted.write(b"two").unwrap();
        let mut packet = [0u8; 8];
        assert_eq!(client.read(&mut packet).unwrap(), 3);
        assert_eq!(&packet[..3], b"one");
        assert_eq!(client.read(&mut packet).unwrap(), 3);
        assert_eq!(&packet[..3], b"two");
        NetworkManager::get_manager().unregister_named_socket(&name, listener.as_ref());
    }

    #[test_case]
    fn test_read_write() {
        let (sock1, sock2) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());

        // Write from sock1 to sock2
        let data = b"Hello, World!";
        let written = sock1.write(data).unwrap();
        assert_eq!(written, data.len());

        // Read from sock2
        let mut buffer = [0u8; 32];
        let read = sock2.read(&mut buffer).unwrap();
        assert_eq!(read, data.len());
        assert_eq!(&buffer[..read], data);
    }

    #[test_case]
    fn test_bidirectional_communication() {
        let (sock1, sock2) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());

        // sock1 -> sock2
        sock1.write(b"ping").unwrap();
        let mut buf = [0u8; 4];
        sock2.read(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");

        // sock2 -> sock1
        sock2.write(b"pong").unwrap();
        let mut buf = [0u8; 4];
        sock1.read(&mut buf).unwrap();
        assert_eq!(&buf, b"pong");
    }

    #[test_case]
    fn test_pending_interrupt_escapes_socket_waits() {
        use crate::arch::Trapframe;
        use crate::ipc::event::{Event, ProcessControlType};
        use crate::sched::scheduler::{
            add_task, register_online_cpu, remove_from_ready_queues, reset,
            set_current_task_for_test,
        };
        use crate::task::{Task, TaskState, TaskType};

        reset();
        let cpu = crate::arch::get_cpu().get_cpuid();
        register_online_cpu(cpu);
        let fixture = Task::new("socket-interrupt".into(), 1, TaskType::Kernel);
        fixture.init();
        let id = add_task(fixture, cpu);
        let task = get_task_by_id(id).unwrap();
        task.set_state(TaskState::Running);
        task.running_cpu.store(cpu, Ordering::SeqCst);
        set_current_task_for_test(cpu, Some(id));
        remove_from_ready_queues(id);
        task.event_queue
            .lock()
            .enqueue(Event::immediate_process_control(
                id as u32,
                ProcessControlType::Interrupt,
            ));

        let (client, server) = LocalSocket::create_connected_pair("client".into(), "server".into());
        let mut frame = Trapframe::new();
        let mut byte = [0];
        assert!(matches!(
            client.read(&mut byte),
            Err(StreamError::Interrupted)
        ));
        assert_eq!(client.peek_record(&mut byte), Err(SocketError::Interrupted));
        assert!(matches!(
            client.recv_handle_blocking(id, &mut frame),
            Err(crate::ipc::IpcError::StreamError(StreamError::Interrupted))
        ));
        // A record receive waits on an empty queue too, interruptibly.
        assert!(matches!(
            client.recv_handle_and_data_blocking(16, id, &mut frame),
            Err(crate::ipc::IpcError::StreamError(StreamError::Interrupted))
        ));
        assert_eq!(
            client.wait_until_ready(ReadyInterest::read(), &mut frame, None, 0),
            SelectWaitOutcome::Interrupted
        );

        // A full transmit buffer must return for the same signal as well.
        let bytes = alloc::vec![0; MAX_STREAM_BUFFER_SIZE];
        assert_eq!(client.write(&bytes).unwrap(), bytes.len());
        assert!(matches!(client.write(&byte), Err(StreamError::Interrupted)));
        assert_eq!(
            client.wait_until_ready(ReadyInterest::write(), &mut frame, None, 0),
            SelectWaitOutcome::Interrupted
        );
        let listener = LocalSocket::new(SocketType::Stream, SocketProtocol::Default);
        *listener.state.write() = SocketState::Listening;
        assert!(matches!(
            listener.accept_blocking(id, &mut frame),
            Err(SocketError::Interrupted)
        ));
        assert_eq!(task.get_state(), TaskState::Running);
        assert_eq!(client.read_waker.waiting_count(), 0);
        assert_eq!(client.write_waker.waiting_count(), 0);
        assert_eq!(client.handle_waker.waiting_count(), 0);
        assert_eq!(listener.accept_waker.waiting_count(), 0);

        // No signal was consumed inside I/O: dispatch belongs to the ABI exit.
        assert!(task.event_queue.lock().dequeue().is_some());
        drop(listener);
        drop(client);
        drop(server);
        set_current_task_for_test(cpu, None);
        task.running_cpu.store(usize::MAX, Ordering::SeqCst);
        drop(task);
        reset();
    }

    #[test_case]
    fn expired_receive_deadline_preserves_queued_data_and_handles() {
        use crate::arch::Trapframe;
        use crate::ipc::SharedMemory;
        use crate::network::socket::socket_ctl;
        use crate::sched::scheduler::{
            add_task, register_online_cpu, remove_from_ready_queues, reset,
            set_current_task_for_test,
        };
        use crate::task::{Task, TaskState, TaskType};

        reset();
        let cpu = crate::arch::get_cpu().get_cpuid();
        register_online_cpu(cpu);
        let fixture = Task::new("socket-timeout".into(), 1, TaskType::Kernel);
        fixture.init();
        let id = add_task(fixture, cpu);
        let task = get_task_by_id(id).unwrap();
        task.set_state(TaskState::Running);
        task.running_cpu.store(cpu, Ordering::SeqCst);
        set_current_task_for_test(cpu, Some(id));
        remove_from_ready_queues(id);

        let (client, server) =
            LocalSocket::create_connected_pair("timeout-client".into(), "timeout-server".into());
        assert_eq!(
            client.control(socket_ctl::SCTL_SOCKET_SET_READ_TIMEOUT_MS, 1),
            Ok(0)
        );
        assert_eq!(
            client.control(socket_ctl::SCTL_SOCKET_GET_READ_TIMEOUT_MS, 0),
            Ok(1)
        );
        assert!(
            client
                .control(
                    socket_ctl::SCTL_SOCKET_SET_READ_TIMEOUT_MS,
                    i32::MAX as usize + 1,
                )
                .is_err()
        );
        assert_eq!(
            client.control(socket_ctl::SCTL_SOCKET_GET_READ_TIMEOUT_MS, 0),
            Ok(1)
        );
        assert_eq!(
            client.control(socket_ctl::SCTL_SOCKET_SET_WRITE_TIMEOUT_MS, 1),
            Ok(0)
        );

        let mut byte = [0u8; 1];
        assert!(matches!(
            client.read_with_sender_until(&mut byte, Some(0)),
            Err(StreamError::TimedOut)
        ));
        // An expired deadline must not hide already available data.
        server.write(b"x").unwrap();
        assert_eq!(
            client.read_with_sender_until(&mut byte, Some(0)).unwrap().0,
            1
        );
        assert_eq!(byte, [b'x']);

        let (sender, receiver) = LocalSocket::create_connected_pair_with_type(
            SocketType::SeqPacket,
            "timeout-packets".into(),
            "timeout-records".into(),
        );
        assert_eq!(
            receiver.control(socket_ctl::SCTL_SOCKET_SET_READ_TIMEOUT_MS, 1),
            Ok(0)
        );
        let memory = SharedMemory::new(4096, 0x3).unwrap();
        sender
            .send_handles_and_data(
                alloc::vec![(
                    KernelObject::from_shared_memory_object(Arc::new(memory)),
                    HandleMetadata::default(),
                )],
                b"packet",
            )
            .unwrap();
        let (handles, data) = receiver.recv_handles_and_data_batch(6, 1).unwrap();
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0].0.as_shared_memory().unwrap().size(), 4096);
        assert_eq!(data, b"packet");

        drop((sender, receiver, server, client));
        set_current_task_for_test(cpu, None);
        task.running_cpu.store(usize::MAX, Ordering::SeqCst);
        drop(task);
        reset();
    }

    #[test_case]
    fn test_peer_observes_close_when_socket_is_dropped() {
        let (sock1, sock2) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());

        drop(sock1);

        let ready = sock2.current_ready(ReadyInterest::rw());
        assert!(
            ready.read && ready.write,
            "EOF/error must not leave poll asleep"
        );

        let mut buffer = [0u8; 8];
        let read = sock2.read(&mut buffer).unwrap();
        assert_eq!(read, 0, "peer read should observe EOF");
        assert!(
            sock2.write(b"closed").is_err(),
            "peer write should fail after remote drop"
        );
    }

    #[test_case]
    fn stream_hangup_follows_peer_handle_close_without_discarding_queued_data() {
        let mut data = [0; 16];
        for kind in [SocketType::Stream, SocketType::SeqPacket] {
            let (client, server) = LocalSocket::create_connected_pair_with_type(
                kind,
                "hup-client".into(),
                "hup-server".into(),
            );
            assert!(!server.is_hung_up());
            client.write(b"queued").unwrap();
            let retained = client.clone();
            client.close_handle();
            assert!(server.is_hung_up());
            assert_eq!(retained.state(), SocketState::Closed);
            assert_eq!(server.read(&mut data).unwrap(), 6);
            assert_eq!(&data[..6], b"queued");
            assert_eq!(server.read(&mut data).unwrap(), 0);
        }
        let (client, server) =
            LocalSocket::create_connected_pair("half-client".into(), "half-server".into());
        client.shutdown(ShutdownHow::Write).unwrap();
        assert!(!server.is_hung_up());
        assert_eq!(server.read(&mut data).unwrap(), 0);
        server.write(b"reply").unwrap();
        assert_eq!(client.read(&mut data).unwrap(), 5);
        server.shutdown(ShutdownHow::Both).unwrap();
        assert!(client.is_hung_up());
        let listener = LocalSocket::new(SocketType::Stream, SocketProtocol::Default);
        assert!(!listener.is_hung_up());
    }
    #[test_case]
    fn test_shutdown_write_rejects_later_writes() {
        let (sock1, sock2) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());

        sock1.shutdown(ShutdownHow::Write).unwrap();

        let mut buffer = [0u8; 8];
        let read = sock2.read(&mut buffer).unwrap();
        assert_eq!(read, 0, "peer read should observe EOF after SHUT_WR");
        assert!(
            sock1.write(b"after-shutdown").is_err(),
            "write should fail after SHUT_WR"
        );
        assert!(
            sock1
                .current_ready(ReadyInterest {
                    read: false,
                    write: true,
                    except: false,
                })
                .write,
            "poll must permit the write to report the SHUT_WR error without sleeping"
        );
    }

    #[test_case]
    fn test_request_response_survives_half_close() {
        let (client, server) =
            LocalSocket::create_connected_pair("client".to_string(), "server".to_string());

        assert_eq!(client.write(b"request").unwrap(), 7);
        client.shutdown(ShutdownHow::Write).unwrap();

        let mut request = [0u8; 16];
        assert_eq!(server.read(&mut request).unwrap(), 7);
        assert_eq!(&request[..7], b"request");
        assert_eq!(server.read(&mut request).unwrap(), 0);

        assert_eq!(server.write(b"response").unwrap(), 8);
        server.shutdown(ShutdownHow::Write).unwrap();

        let mut response = [0u8; 16];
        assert_eq!(client.read(&mut response).unwrap(), 8);
        assert_eq!(&response[..8], b"response");
        assert_eq!(client.read(&mut response).unwrap(), 0);
    }

    #[test_case]
    fn test_nonblocking_peer_drop_returns_eof() {
        let (sock1, sock2) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());

        sock2.set_nonblocking(true);
        drop(sock1);

        let mut buffer = [0u8; 8];
        let read = sock2.read(&mut buffer).unwrap();
        assert_eq!(read, 0, "non-blocking peer read should observe EOF");
    }

    #[test_case]
    fn test_nonblocking_write_backpressure_recovers_after_peer_read() {
        let (writer, reader) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());
        writer.set_nonblocking(true);

        let payload = alloc::vec![0x5a; MAX_STREAM_BUFFER_SIZE + 1];
        assert_eq!(writer.write(&payload).unwrap(), MAX_STREAM_BUFFER_SIZE);
        assert!(matches!(
            writer.write(&payload[MAX_STREAM_BUFFER_SIZE..]),
            Err(StreamError::WouldBlock)
        ));
        assert!(
            !writer.current_ready(ReadyInterest::write()).write,
            "a full peer buffer must not report POLLOUT"
        );

        let mut byte = [0u8; 1];
        assert_eq!(reader.read(&mut byte).unwrap(), 1);
        assert!(
            writer.current_ready(ReadyInterest::write()).write,
            "peer consumption must restore POLLOUT"
        );
        assert_eq!(writer.write(&payload[..1]).unwrap(), 1);
    }

    #[test_case]
    fn test_handle_transfer_send_recv() {
        use crate::ipc::SharedMemory;
        use crate::object::handle::{AccessMode, HandleType};
        use alloc::sync::Arc;

        // Create a connected socket pair
        let (sock1, sock2) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());

        // Create a shared memory object to transfer
        let shmem = match SharedMemory::new(4096, 0x3) {
            // READ | WRITE
            Ok(shmem) => shmem,
            Err(_) => {
                crate::println!("SharedMemory::new failed, skipping test");
                return;
            }
        };
        let shmem_obj = KernelObject::from_shared_memory_object(Arc::new(shmem));

        // Send handle from sock1 to sock2
        let metadata = HandleMetadata {
            handle_type: HandleType::IpcChannel,
            access_mode: AccessMode::WriteOnly,
            special_semantics: Some(crate::object::handle::SpecialSemantics::CloseOnExec),
        };
        let expected_metadata = metadata.clone();
        let result = sock1.send_handle(shmem_obj, metadata);
        assert!(result.is_ok(), "send_handle should succeed");

        // Receive handle at sock2
        let received = sock2.recv_handle();
        assert!(received.is_ok(), "recv_handle should succeed");

        // Verify it's a SharedMemory object
        let (received_obj, received_metadata) = received.unwrap();
        assert!(
            received_obj.as_shared_memory().is_some(),
            "Received object should be SharedMemory"
        );
        assert_eq!(received_metadata.handle_type, expected_metadata.handle_type);
        assert_eq!(received_metadata.access_mode, AccessMode::WriteOnly);
        assert_eq!(
            received_metadata.special_semantics,
            expected_metadata.special_semantics
        );
    }

    #[test_case]
    fn test_handle_transfer_multiple_handles() {
        use crate::ipc::SharedMemory;
        use alloc::sync::Arc;

        // Create a connected socket pair
        let (sock1, sock2) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());

        // Send multiple handles
        for i in 0..3 {
            if let Ok(shmem) = SharedMemory::new(4096 * (i + 1), 0x3) {
                let shmem_obj = KernelObject::from_shared_memory_object(Arc::new(shmem));
                assert!(
                    sock1
                        .send_handle(shmem_obj, HandleMetadata::default())
                        .is_ok()
                );
            }
        }

        // Receive all handles
        for _ in 0..3 {
            let received = sock2.recv_handle();
            assert!(received.is_ok(), "recv_handle should succeed");
            assert!(
                received.unwrap().0.as_shared_memory().is_some(),
                "Received object should be SharedMemory"
            );
        }

        // Queue should be empty now
        let result = sock2.recv_handle();
        assert!(
            result.is_err(),
            "recv_handle should fail when queue is empty"
        );
    }

    #[test_case]
    fn test_handle_transfer_on_disconnected_socket() {
        use crate::ipc::SharedMemory;
        use alloc::sync::Arc;

        // Create an unconnected socket
        let sock = LocalSocket::new(SocketType::Stream, SocketProtocol::Default);

        // Try to send handle on disconnected socket
        if let Ok(shmem) = SharedMemory::new(4096, 0x3) {
            // READ | WRITE
            let shmem_obj = KernelObject::from_shared_memory_object(Arc::new(shmem));
            let result = sock.send_handle(shmem_obj, HandleMetadata::default());
            assert!(
                result.is_err(),
                "send_handle should fail on disconnected socket"
            );
        }

        // Try to receive handle on disconnected socket
        let result = sock.recv_handle();
        assert!(
            result.is_err(),
            "recv_handle should fail on disconnected socket"
        );
    }

    #[test_case]
    fn test_handle_transfer_empty_queue() {
        // Create a connected socket pair
        let (_, sock2) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());

        // Try to receive from empty queue
        let result = sock2.recv_handle();
        assert!(
            result.is_err(),
            "recv_handle should fail when queue is empty"
        );
    }

    #[test_case]
    fn a_blocking_record_receive_takes_a_queued_record_and_reports_a_gone_peer() {
        use crate::ipc::{IpcError, SharedMemory};
        use alloc::sync::Arc;

        let (sender, receiver) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());
        let shared_memory = match SharedMemory::new(4096, 0x3) {
            Ok(shared_memory) => shared_memory,
            Err(_) => return,
        };
        let object = KernelObject::from_shared_memory_object(Arc::new(shared_memory));
        sender
            .send_handle_and_data(object, HandleMetadata::default(), b"request")
            .unwrap();
        let mut frame = crate::arch::Trapframe::new();
        let (_, _, data) = receiver
            .recv_handle_and_data_blocking(16, 0, &mut frame)
            .unwrap();
        assert_eq!(data.as_slice(), b"request");

        // Nothing more can come once the peer is gone: no wait.
        drop(sender);
        assert!(matches!(
            receiver.recv_handle_and_data_blocking(16, 0, &mut frame),
            Err(IpcError::PeerClosed)
        ));
    }

    #[test_case]
    fn test_handle_data_record_is_retained_when_receive_buffer_is_too_small() {
        use crate::ipc::{IpcError, SharedMemory};
        use alloc::sync::Arc;

        let (sender, receiver) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());
        let shared_memory = match SharedMemory::new(4096, 0x3) {
            Ok(shared_memory) => shared_memory,
            Err(_) => return,
        };
        let object = KernelObject::from_shared_memory_object(Arc::new(shared_memory));
        let second_memory = match SharedMemory::new(4096, 0x3) {
            Ok(shared_memory) => shared_memory,
            Err(_) => return,
        };
        let second_object = KernelObject::from_shared_memory_object(Arc::new(second_memory));

        sender
            .send_handle_and_data(object, HandleMetadata::default(), b"record")
            .unwrap();
        sender
            .send_handle_and_data(second_object, HandleMetadata::default(), b"two")
            .unwrap();

        assert!(matches!(
            receiver.recv_handle_and_data(3),
            Err(IpcError::BufferTooSmall { required: 6 })
        ));

        let (_, _, data) = receiver.recv_handle_and_data(6).unwrap();
        assert_eq!(data.as_slice(), b"record");
        let (_, _, second_data) = receiver.recv_handle_and_data(3).unwrap();
        assert_eq!(second_data.as_slice(), b"two");
        assert!(matches!(
            receiver.recv_handle_and_data(6),
            Err(IpcError::ChannelEmpty)
        ));
    }

    #[test_case]
    fn test_multiple_handles_and_data_keep_ancillary_order() {
        use crate::ipc::{IpcError, SharedMemory};
        use alloc::sync::Arc;

        let (sender, receiver) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());
        let mut handles = Vec::new();
        for size in [4096, 8192, 12288] {
            let shared_memory = match SharedMemory::new(size, 0x3) {
                Ok(shared_memory) => shared_memory,
                Err(_) => return,
            };
            handles.push((
                KernelObject::from_shared_memory_object(Arc::new(shared_memory)),
                HandleMetadata::default(),
            ));
        }

        sender.send_handles_and_data(handles, b"batch").unwrap();

        assert!(matches!(
            receiver.recv_handle_and_data(5),
            Err(IpcError::ChannelEmpty)
        ));
        let (first, _) = receiver.recv_handle().unwrap();
        let (second, _) = receiver.recv_handle().unwrap();
        assert_eq!(first.as_shared_memory().unwrap().size(), 4096);
        assert_eq!(second.as_shared_memory().unwrap().size(), 8192);

        let (third, _, data) = receiver.recv_handle_and_data(5).unwrap();
        assert_eq!(third.as_shared_memory().unwrap().size(), 12288);
        assert_eq!(data.as_slice(), b"batch");
    }

    #[test_case]
    fn test_linux_ancillary_batch_receives_all_handles_atomically() {
        use crate::ipc::{IpcError, SharedMemory};
        use alloc::sync::Arc;

        let (sender, receiver) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());
        let mut handles = Vec::new();
        for size in [4096, 8192] {
            let memory = SharedMemory::new(size, 0x3).unwrap();
            handles.push((
                KernelObject::from_shared_memory_object(Arc::new(memory)),
                HandleMetadata::default(),
            ));
        }
        sender.send_handles_and_data(handles, b"mojo").unwrap();

        assert!(matches!(
            receiver.recv_handles_and_data_batch(4, 1),
            Err(IpcError::BufferTooSmall { required: 2 })
        ));
        let (received, data) = receiver.recv_handles_and_data_batch(4, 2).unwrap();
        assert_eq!(received.len(), 2);
        assert_eq!(received[0].0.as_shared_memory().unwrap().size(), 4096);
        assert_eq!(received[1].0.as_shared_memory().unwrap().size(), 8192);
        assert_eq!(data.as_slice(), b"mojo");
        assert!(matches!(
            receiver.recv_handles_and_data_batch(4, 2),
            Err(IpcError::ChannelEmpty)
        ));
    }

    #[test_case]
    fn test_stream_and_handle_data_records_keep_send_order() {
        use crate::ipc::{IpcError, SharedMemory};
        use alloc::sync::Arc;

        let (sender, receiver) =
            LocalSocket::create_connected_pair("server".to_string(), "client".to_string());
        let shared_memory = match SharedMemory::new(4096, 0x3) {
            Ok(shared_memory) => shared_memory,
            Err(_) => return,
        };
        let object = KernelObject::from_shared_memory_object(Arc::new(shared_memory));
        let handle_only_memory = match SharedMemory::new(4096, 0x3) {
            Ok(shared_memory) => shared_memory,
            Err(_) => return,
        };
        let handle_only_object =
            KernelObject::from_shared_memory_object(Arc::new(handle_only_memory));

        sender.write(b"before").unwrap();
        sender
            .send_handle_and_data(object, HandleMetadata::default(), b"record")
            .unwrap();
        sender
            .send_handle(handle_only_object, HandleMetadata::default())
            .unwrap();
        sender.write(b"after").unwrap();

        assert!(receiver.current_ready(ReadyInterest::read()).read);
        assert!(matches!(
            receiver.recv_handle_and_data(6),
            Err(IpcError::ChannelEmpty)
        ));

        let mut before = [0u8; 6];
        assert_eq!(receiver.read(&mut before).unwrap(), before.len());
        assert_eq!(&before, b"before");
        assert!(matches!(
            receiver.read(&mut before),
            Err(StreamError::WouldBlock)
        ));

        let (_, _, record) = receiver.recv_handle_and_data(6).unwrap();
        assert_eq!(record.as_slice(), b"record");

        assert!(matches!(
            receiver.read(&mut before),
            Err(StreamError::WouldBlock)
        ));
        assert!(receiver.recv_handle().is_ok());

        let mut after = [0u8; 5];
        assert_eq!(receiver.read(&mut after).unwrap(), after.len());
        assert_eq!(&after, b"after");
    }
}
