//! UDP protocol layer
//!
//! This module provides UDP datagram handling for the network stack.
//! It implements the NetworkLayer trait and provides UDP socket functionality.

use crate::sync::{IrqRwSpinLock, IrqSpinLock};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use crate::network::Ipv4Address;
use crate::network::protocol_stack::{LayerContext, NetworkLayer, NetworkLayerStats, SocketConfig};
use crate::network::socket::{
    Inet4SocketAddress, SocketAddress, SocketControl, SocketError, SocketObject, SocketProtocol,
    SocketState, SocketType,
};
use crate::object::capability::{ControlOps, selectable::Selectable};
use crate::println;
use crate::sched::scheduler::current_task_id;

const MAX_SOCKET_TIMEOUT_MS: usize = i32::MAX as usize;
const LOG_UDP_PACKET_TRACE: bool = false;

/// Select a source address and interface for a UDP destination.
fn select_local_endpoint(
    network: Option<&crate::network::NetworkManager>,
    bound_interface: Option<&str>,
    bound_address: Option<[u8; 4]>,
    destination: [u8; 4],
) -> ([u8; 4], Option<String>) {
    let ip_layer = network.and_then(|network| network.get_layer("ip"));
    let ipv4 = ip_layer.as_ref().and_then(|layer| {
        layer
            .as_any()
            .downcast_ref::<crate::network::ipv4::Ipv4Layer>()
    });

    if let Some(interface) = bound_interface {
        let address = match bound_address {
            Some(address) if address != [0; 4] => address,
            _ => ipv4
                .and_then(|layer| layer.get_primary_ip(interface))
                .map_or([0; 4], |address| address.as_bytes()),
        };
        return (address, Some(interface.into()));
    }

    if let Some(address) = bound_address
        && address != [0; 4]
    {
        let interface =
            ipv4.and_then(|layer| layer.interface_for_address(Ipv4Address::from_bytes(address)));
        return (address, interface);
    }

    if let Some((interface, address, _)) =
        ipv4.and_then(|layer| layer.select_source(Ipv4Address::from_bytes(destination)))
    {
        return (address.as_bytes(), Some(interface));
    }

    if let Some(interface) = network.and_then(|network| network.get_default_interface()) {
        let address = ipv4
            .and_then(|layer| layer.get_primary_ip(interface.name()))
            .map_or([0; 4], |address| address.as_bytes());
        return (address, Some(interface.name().into()));
    }

    ([0; 4], None)
}

/// UDP header (8 bytes)
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct UdpHeader {
    /// Source port
    pub src_port: u16,
    /// Destination port
    pub dst_port: u16,
    /// Length (header + data)
    pub length: u16,
    /// Checksum
    pub checksum: u16,
}

impl UdpHeader {
    /// Create a new UDP header
    pub fn new(src_port: u16, dst_port: u16, length: u16) -> Self {
        Self {
            src_port,
            dst_port,
            length,
            checksum: 0,
        }
    }

    /// Calculate UDP checksum
    pub fn calculate_checksum(&self, src_ip: [u8; 4], dst_ip: [u8; 4], data: &[u8]) -> u16 {
        let mut sum: u32 = 0;

        // Pseudo-header: src IP (4) + dst IP (4) + zero (1) + protocol (1) + UDP length (2)
        sum += u16::from_be_bytes([src_ip[0], src_ip[1]]) as u32;
        sum = (sum & 0xFFFF) + (sum >> 16);
        sum += u16::from_be_bytes([src_ip[2], src_ip[3]]) as u32;
        sum = (sum & 0xFFFF) + (sum >> 16);
        sum += u16::from_be_bytes([dst_ip[0], dst_ip[1]]) as u32;
        sum = (sum & 0xFFFF) + (sum >> 16);
        sum += u16::from_be_bytes([dst_ip[2], dst_ip[3]]) as u32;
        sum = (sum & 0xFFFF) + (sum >> 16);
        sum += 17u32; // UDP protocol number
        sum = (sum & 0xFFFF) + (sum >> 16);
        sum += self.length as u32;
        sum = (sum & 0xFFFF) + (sum >> 16);

        // UDP header (except checksum field)
        sum += self.src_port as u32;
        sum = (sum & 0xFFFF) + (sum >> 16);
        sum += self.dst_port as u32;
        sum = (sum & 0xFFFF) + (sum >> 16);
        sum += self.length as u32;
        sum = (sum & 0xFFFF) + (sum >> 16);

        // Data
        for chunk in data.chunks(2) {
            if chunk.len() == 2 {
                sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
                sum = (sum & 0xFFFF) + (sum >> 16);
            } else if chunk.len() == 1 {
                sum += (chunk[0] as u32) << 8;
                sum = (sum & 0xFFFF) + (sum >> 16);
            }
        }

        // Final carry
        while sum >> 16 != 0 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }

        !sum as u16
    }

    /// Serialize header to bytes
    pub fn to_bytes(&self) -> [u8; 8] {
        let mut bytes = [0u8; 8];
        bytes[0..2].copy_from_slice(&self.src_port.to_be_bytes());
        bytes[2..4].copy_from_slice(&self.dst_port.to_be_bytes());
        bytes[4..6].copy_from_slice(&self.length.to_be_bytes());
        bytes[6..8].copy_from_slice(&self.checksum.to_be_bytes());
        bytes
    }

    /// Parse header from bytes
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 8 {
            return None;
        }

        Some(Self {
            src_port: u16::from_be_bytes([bytes[0], bytes[1]]),
            dst_port: u16::from_be_bytes([bytes[2], bytes[3]]),
            length: u16::from_be_bytes([bytes[4], bytes[5]]),
            checksum: u16::from_be_bytes([bytes[6], bytes[7]]),
        })
    }
}

/// UDP socket
///
/// Implements SocketObject for UDP datagram communication.
pub struct UdpSocket {
    /// Keeps the socket's network domain alive while the socket exists.
    _network: Option<Arc<crate::network::NetworkManager>>,
    /// Serializes bind, connect autobind and first send with interface selection.
    binding_lock: IrqSpinLock<()>,
    /// Local address
    local_addr: IrqRwSpinLock<Option<SocketAddress>>,
    /// Remote address (for connected sockets)
    remote_addr: IrqRwSpinLock<Option<SocketAddress>>,
    /// Interface selected for outgoing datagrams
    bound_interface: IrqRwSpinLock<Option<String>>,
    /// Send buffer
    send_buffer: IrqSpinLock<Vec<Vec<u8>>>,
    /// Receive buffer
    recv_buffer: IrqSpinLock<Vec<Vec<u8>>>,
    /// Socket state
    state: IrqRwSpinLock<SocketState>,
    /// Reference to UDP layer
    udp_layer: Arc<UdpLayer>,
    /// Weak self reference for registration
    self_weak: Weak<UdpSocket>,
    /// Receive waker for blocking I/O
    recv_waker: IrqSpinLock<Option<alloc::sync::Arc<crate::sync::Waker>>>,
    /// Send waker for blocking I/O
    send_waker: IrqSpinLock<Option<alloc::sync::Arc<crate::sync::Waker>>>,
    /// Blocking mode (default: true)
    blocking_mode: IrqSpinLock<bool>,
    /// Read timeout in milliseconds. Zero means no timeout.
    read_timeout_ms: IrqSpinLock<u64>,
    /// Write timeout in milliseconds. Zero means no timeout.
    write_timeout_ms: IrqSpinLock<u64>,
}

impl UdpSocket {
    /// Create a new UDP socket
    pub fn new(udp_layer: Arc<UdpLayer>) -> Arc<Self> {
        let network = udp_layer.network.get();
        Arc::new_cyclic(|weak| Self {
            _network: network,
            binding_lock: IrqSpinLock::new(()),
            local_addr: IrqRwSpinLock::new(None),
            remote_addr: IrqRwSpinLock::new(None),
            bound_interface: IrqRwSpinLock::new(None),
            send_buffer: IrqSpinLock::new(Vec::new()),
            recv_buffer: IrqSpinLock::new(Vec::new()),
            state: IrqRwSpinLock::new(SocketState::Unconnected),
            udp_layer,
            self_weak: weak.clone(),
            recv_waker: IrqSpinLock::new(None),
            send_waker: IrqSpinLock::new(None),
            blocking_mode: IrqSpinLock::new(true),
            read_timeout_ms: IrqSpinLock::new(0),
            write_timeout_ms: IrqSpinLock::new(0),
        })
    }

    /// Deliver received datagram to this socket
    pub fn deliver_datagram(&self, data: Vec<u8>) {
        self.recv_buffer.lock().push(data);
        // Wake up any waiting reader
        if let Some(waker) = self.recv_waker.lock().as_ref() {
            waker.wake_one();
        }
    }

    /// Bind outgoing datagrams to a network interface.
    ///
    /// # Arguments
    ///
    /// * `interface` - Registered interface name to use for transmission.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the interface exists, otherwise
    /// [`SocketError::AddressNotAvailable`].
    pub fn bind_interface(&self, interface: &str) -> Result<(), SocketError> {
        let _binding = self.binding_lock.lock();
        if self
            .udp_layer
            .network
            .get()
            .and_then(|network| network.get_interface(interface))
            .is_none()
        {
            return Err(SocketError::AddressNotAvailable);
        }
        // The port registry includes interface scope. Keep it immutable once bound.
        if self.local_addr.read().is_some() {
            return if self.bound_interface.read().as_deref() == Some(interface) {
                Ok(())
            } else {
                Err(SocketError::InvalidArgument)
            };
        }
        *self.bound_interface.write() = Some(interface.into());
        Ok(())
    }

    fn accepts_interface(&self, interface: Option<&str>) -> bool {
        let bound = self.bound_interface.read();
        match (bound.as_deref(), interface) {
            (Some(expected), Some(actual)) => expected == actual,
            (Some(_), None) => false,
            (None, _) => true,
        }
    }

    fn timeout_ms_to_ns(timeout_ms: u64) -> Option<u64> {
        if timeout_ms == 0 {
            None
        } else {
            Some(timeout_ms.saturating_mul(crate::timer::NANOSECONDS_PER_MILLISECOND))
        }
    }

    fn read_timeout_ns(&self) -> Option<u64> {
        Self::timeout_ms_to_ns(*self.read_timeout_ms.lock())
    }

    fn set_read_timeout_ms(&self, timeout_ms: usize) -> Result<(), SocketError> {
        if timeout_ms > MAX_SOCKET_TIMEOUT_MS {
            return Err(SocketError::InvalidArgument);
        }
        *self.read_timeout_ms.lock() = timeout_ms as u64;
        Ok(())
    }

    fn set_write_timeout_ms(&self, timeout_ms: usize) -> Result<(), SocketError> {
        if timeout_ms > MAX_SOCKET_TIMEOUT_MS {
            return Err(SocketError::InvalidArgument);
        }
        *self.write_timeout_ms.lock() = timeout_ms as u64;
        Ok(())
    }

    fn bind_for_connected_peer(&self, destination: [u8; 4]) -> Result<(), SocketError> {
        let _binding = self.binding_lock.lock();
        let current = self.local_addr.read().clone();
        let bound_address = match current {
            Some(SocketAddress::Inet(address)) => Some(address.addr),
            _ => None,
        };
        let requested_interface = self.bound_interface.read().clone();
        let network = self.udp_layer.network.get();
        let (source_address, _selected_interface) = select_local_endpoint(
            network.as_deref(),
            requested_interface.as_deref(),
            bound_address,
            destination,
        );
        if source_address == [0; 4] {
            return Err(SocketError::NoRoute);
        }

        let port = match current {
            Some(SocketAddress::Inet(address)) => address.port,
            _ => {
                let port = self.udp_layer.allocate_port();
                self.udp_layer.register_port(port, self.self_weak.clone())?;
                port
            }
        };
        *self.local_addr.write() = Some(SocketAddress::Inet(Inet4SocketAddress::new(
            source_address,
            port,
        )));
        Ok(())
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        if let Some(SocketAddress::Inet(inet)) = self.local_addr.read().clone() {
            self.udp_layer.unregister_socket(inet.port, &self.self_weak);
        }

        *self.state.write() = SocketState::Closed;

        if let Some(waker) = self.recv_waker.lock().as_ref() {
            waker.wake_all();
        }
        if let Some(waker) = self.send_waker.lock().as_ref() {
            waker.wake_all();
        }

        crate::network::NetworkManager::get_manager()
            .remove_socket_by_ptr(self as *const Self as usize);
    }
}

impl SocketObject for UdpSocket {
    fn socket_type(&self) -> SocketType {
        SocketType::Datagram
    }

    fn socket_domain(&self) -> crate::network::socket::SocketDomain {
        crate::network::socket::SocketDomain::Inet4
    }

    fn socket_protocol(&self) -> SocketProtocol {
        SocketProtocol::Udp
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }

    fn as_selectable(&self) -> Option<&dyn crate::object::capability::Selectable> {
        Some(self)
    }

    fn as_control_ops(&self) -> Option<&dyn crate::object::capability::ControlOps> {
        Some(self)
    }

    fn sendto(
        &self,
        data: &[u8],
        address: &SocketAddress,
        _flags: u32,
    ) -> Result<usize, SocketError> {
        if !matches!(address, SocketAddress::Unspecified) {
            crate::shield::authorization::connect(crate::shield::authorization::Target::Internet)?;
        }
        // send() on a connected UDP socket omits the destination. Resolve
        // that omission to the peer selected by connect(), as TCP does.
        let destination = match address {
            SocketAddress::Unspecified => self
                .remote_addr
                .read()
                .clone()
                .ok_or(SocketError::NotConnected)?,
            address => address.clone(),
        };
        match &destination {
            SocketAddress::Inet(inet) => {
                let addr = inet.addr;
                let port = inet.port;
                // Queue the datagram for sending
                let datagram = data.to_vec();
                {
                    let mut buffer = self.send_buffer.lock();
                    buffer.push(datagram.clone());
                }

                // Update state
                *self.remote_addr.write() = Some(destination.clone());
                *self.state.write() = SocketState::Connected;

                // Try to send through UDP layer
                self.udp_layer.send_datagram(self, addr, port, datagram)?;

                Ok(data.len())
            }
            _ => Err(SocketError::InvalidAddress),
        }
    }

    fn recvfrom(
        &self,
        buffer: &mut [u8],
        _flags: u32,
    ) -> Result<(usize, SocketAddress), SocketError> {
        let blocking = !self.is_nonblocking();
        let deadline = self
            .read_timeout_ns()
            .map(|timeout| crate::timer::get_time_ns().saturating_add(timeout));

        loop {
            if blocking {
                let interest = crate::object::capability::selectable::ReadyInterest {
                    read: true,
                    write: false,
                    except: false,
                };
                let Some(task) = crate::task::mytask() else {
                    return Err(SocketError::WouldBlock);
                };
                let trapframe = task.get_trapframe();
                let remaining = deadline.map(|end| end.saturating_sub(crate::timer::get_time_ns()));
                if remaining == Some(0) {
                    return Err(SocketError::TimedOut);
                }
                let outcome = Selectable::wait_until_ready(self, interest, trapframe, remaining, 0);
                match outcome {
                    crate::object::capability::selectable::SelectWaitOutcome::TimedOut => {
                        return Err(SocketError::TimedOut);
                    }
                    crate::object::capability::selectable::SelectWaitOutcome::Interrupted => {
                        return Err(SocketError::Interrupted);
                    }
                    crate::object::capability::selectable::SelectWaitOutcome::Ready => {}
                }
            }

            let mut recv_buf = self.recv_buffer.lock();

            if recv_buf.is_empty() {
                if !blocking {
                    return Err(SocketError::WouldBlock);
                }
                continue;
            }

            let datagram = recv_buf.remove(0);
            let len = buffer.len().min(datagram.len());
            buffer[..len].copy_from_slice(&datagram[..len]);

            return Ok((
                len,
                self.remote_addr
                    .read()
                    .clone()
                    .unwrap_or(SocketAddress::Unspecified),
            ));
        }
    }
}

impl SocketControl for UdpSocket {
    fn bind(&self, address: &SocketAddress) -> Result<(), SocketError> {
        let _binding = self.binding_lock.lock();
        if self.local_addr.read().is_some() {
            return Err(SocketError::InvalidArgument);
        }
        match address {
            SocketAddress::Inet(inet) => {
                let addr = inet.addr;
                let port = if inet.port == 0 {
                    self.udp_layer.allocate_port()
                } else {
                    inet.port
                };
                let mut config = SocketConfig::new();
                config.set("udp_local_port", &port.to_be_bytes());
                config.set("ip_local", &addr);

                // Configure UDP layer
                self.udp_layer
                    .configure_socket(self.self_weak.clone(), &config)?;

                *self.local_addr.write() =
                    Some(SocketAddress::Inet(Inet4SocketAddress::new(addr, port)));
                *self.state.write() = SocketState::Bound;
                Ok(())
            }
            _ => Err(SocketError::InvalidAddress),
        }
    }

    fn connect(&self, address: &SocketAddress) -> Result<(), SocketError> {
        crate::shield::authorization::connect(crate::shield::authorization::Target::Internet)?;
        match address {
            SocketAddress::Inet(inet) => {
                // POSIX UDP connect implicitly binds an unbound socket and
                // selects the route's source address. Callers rely on
                // getsockname() immediately after connect() to discover it.
                self.bind_for_connected_peer(inet.addr)?;
                *self.remote_addr.write() = Some(address.clone());
                *self.state.write() = SocketState::Connected;
                Ok(())
            }
            _ => Err(SocketError::InvalidAddress),
        }
    }

    fn listen(&self, _backlog: usize) -> Result<(), SocketError> {
        Err(SocketError::NotSupported)
    }

    fn accept(&self) -> Result<Arc<dyn SocketObject>, SocketError> {
        Err(SocketError::NotSupported)
    }

    fn getpeername(&self) -> Result<SocketAddress, SocketError> {
        self.remote_addr
            .read()
            .clone()
            .ok_or(SocketError::NotConnected)
    }

    fn getsockname(&self) -> Result<SocketAddress, SocketError> {
        self.local_addr
            .read()
            .clone()
            .ok_or(SocketError::InvalidAddress)
    }

    fn shutdown(&self, _how: crate::network::socket::ShutdownHow) -> Result<(), SocketError> {
        *self.state.write() = SocketState::Closed;
        Ok(())
    }

    fn is_connected(&self) -> bool {
        *self.state.read() == SocketState::Connected
    }

    fn state(&self) -> SocketState {
        *self.state.read()
    }
}

impl crate::ipc::StreamIpcOps for UdpSocket {
    fn is_connected(&self) -> bool {
        SocketControl::is_connected(self)
    }

    fn peer_count(&self) -> usize {
        if SocketControl::is_connected(self) {
            1
        } else {
            0
        }
    }

    fn description(&self) -> String {
        alloc::format!("UDP socket")
    }
}

impl crate::object::capability::StreamOps for UdpSocket {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, crate::object::capability::StreamError> {
        let (len, _) = self.recvfrom(buffer, 0).map_err(|e| match e {
            SocketError::WouldBlock => crate::object::capability::StreamError::WouldBlock,
            SocketError::TimedOut => crate::object::capability::StreamError::TimedOut,
            SocketError::Interrupted => crate::object::capability::StreamError::Interrupted,
            _ => crate::object::capability::StreamError::Other("udp recv error".into()),
        })?;
        Ok(len)
    }

    fn write(&self, data: &[u8]) -> Result<usize, crate::object::capability::StreamError> {
        self.sendto(data, &SocketAddress::Unspecified, 0)
            .map_err(|err| match err {
                SocketError::WouldBlock => crate::object::capability::StreamError::WouldBlock,
                SocketError::TimedOut => crate::object::capability::StreamError::TimedOut,
                SocketError::Interrupted => crate::object::capability::StreamError::Interrupted,
                SocketError::InvalidAddress => {
                    crate::object::capability::StreamError::InvalidArgument
                }
                SocketError::NotConnected => crate::object::capability::StreamError::BrokenPipe,
                SocketError::NotSupported => crate::object::capability::StreamError::NotSupported,
                _ => crate::object::capability::StreamError::Other("udp send error".into()),
            })?;
        Ok(data.len())
    }
}

impl crate::object::capability::CloneOps for UdpSocket {
    fn custom_clone(&self) -> crate::object::KernelObject {
        crate::object::KernelObject::from_socket_object(UdpSocket::new(self.udp_layer.clone()))
    }
}

impl crate::object::capability::Selectable for UdpSocket {
    fn current_ready(
        &self,
        interest: crate::object::capability::selectable::ReadyInterest,
    ) -> crate::object::capability::selectable::ReadySet {
        let mut ready = crate::object::capability::selectable::ReadySet::none();

        if interest.read {
            let recv_buf = self.recv_buffer.lock();
            ready.read = !recv_buf.is_empty();
        }

        if interest.write {
            // UDP writes are always ready (no congestion control)
            ready.write = true;
        }

        ready
    }

    fn subscribe_readiness(
        &self,
        interest: crate::object::capability::selectable::ReadyInterest,
        waiter: &Arc<crate::sync::Waker>,
    ) -> Option<Vec<crate::sync::readiness::ReadinessRegistration>> {
        let mut registrations = Vec::new();
        if interest.read {
            let waker = self
                .recv_waker
                .lock()
                .get_or_insert_with(|| Arc::new(crate::sync::Waker::new_interruptible("udp_recv")))
                .clone();
            registrations.push(waker.subscribe_readiness(waiter));
        }
        if interest.write {
            let waker = self
                .send_waker
                .lock()
                .get_or_insert_with(|| Arc::new(crate::sync::Waker::new_interruptible("udp_send")))
                .clone();
            registrations.push(waker.subscribe_readiness(waiter));
        }
        Some(registrations)
    }

    fn wait_until_ready(
        &self,
        interest: crate::object::capability::selectable::ReadyInterest,
        trapframe: &mut crate::arch::Trapframe,
        timeout_ns: Option<u64>,
        _min_wait_ns: u64,
    ) -> crate::object::capability::selectable::SelectWaitOutcome {
        let current = self.current_ready(interest);
        if (interest.read && current.read) || (interest.write && current.write) {
            return crate::object::capability::selectable::SelectWaitOutcome::Ready;
        }

        let task_id = {
            use crate::arch::get_cpu;
            let cpu_id = get_cpu().get_cpuid();
            current_task_id(cpu_id).unwrap_or(0)
        };

        let woke = if interest.read {
            let waker = {
                let mut waker_lock = self.recv_waker.lock();
                waker_lock
                    .get_or_insert_with(|| {
                        alloc::sync::Arc::new(crate::sync::Waker::new_interruptible("udp_recv"))
                    })
                    .clone()
            };
            waker.wait_with_timeout(task_id, trapframe, timeout_ns)
        } else {
            true
        };

        if timeout_ns.is_some() && !woke {
            let after = self.current_ready(interest);
            if (interest.read && !after.read) && (interest.write && !after.write) {
                return crate::object::capability::selectable::SelectWaitOutcome::TimedOut;
            }
        }

        crate::object::capability::selectable::SelectWaitOutcome::Ready
    }

    fn set_nonblocking(&self, enabled: bool) {
        *self.blocking_mode.lock() = !enabled;
    }

    fn is_nonblocking(&self) -> bool {
        !*self.blocking_mode.lock()
    }
}

impl ControlOps for UdpSocket {
    fn control(&self, command: u32, arg: usize) -> Result<i32, &'static str> {
        match command {
            crate::network::socket::socket_ctl::SCTL_SOCKET_SET_NONBLOCK => {
                self.set_nonblocking(arg != 0);
                Ok(0)
            }
            crate::network::socket::socket_ctl::SCTL_SOCKET_GET_NONBLOCK => {
                Ok(if self.is_nonblocking() { 1 } else { 0 })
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
                Ok(*self.read_timeout_ms.lock() as i32)
            }
            crate::network::socket::socket_ctl::SCTL_SOCKET_GET_WRITE_TIMEOUT_MS => {
                Ok(*self.write_timeout_ms.lock() as i32)
            }
            _ => Err("Unknown control command"),
        }
    }

    fn supported_control_commands(&self) -> alloc::vec::Vec<(u32, &'static str)> {
        alloc::vec![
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

struct PortBinding {
    socket: Weak<UdpSocket>,
    interface: Option<String>,
}

/// UDP layer: interface-scoped port reservations and datagram delivery.
pub struct UdpLayer {
    /// Port-to-socket mapping for receiving datagrams
    port_map: IrqRwSpinLock<BTreeMap<u16, Vec<PortBinding>>>,
    /// Port allocation (ephemeral ports start from 49152)
    next_ephemeral_port: IrqSpinLock<u16>,
    /// Statistics
    stats: IrqRwSpinLock<NetworkLayerStats>,
    self_weak: Weak<UdpLayer>,
    /// The network this layer belongs to.
    network: crate::network::protocol_stack::LayerNetwork,
}

impl UdpLayer {
    /// Create a new UDP layer
    pub fn new() -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            port_map: IrqRwSpinLock::new(BTreeMap::new()),
            next_ephemeral_port: IrqSpinLock::new(49152),
            stats: IrqRwSpinLock::new(NetworkLayerStats::default()),
            self_weak: weak.clone(),
            network: crate::network::protocol_stack::LayerNetwork::new(),
        })
    }

    /// Initialize and register the UDP layer with NetworkManager
    ///
    /// Registers with NetworkManager and registers itself with Ipv4Layer
    /// for protocol number 17 (UDP).
    ///
    /// # Panics
    ///
    /// Panics if Ipv4Layer is not registered (must be initialized first).
    pub fn init(network_manager: &Arc<crate::network::NetworkManager>) {
        let layer = Self::new();
        layer.network.attach(network_manager);
        network_manager.register_layer("udp", layer.clone());

        // Register with IPv4 layer for UDP packets (protocol 17)
        let ipv4 = network_manager
            .get_layer("ip")
            .expect("Ipv4Layer must be initialized before UdpLayer");
        ipv4.register_protocol(crate::network::ipv4::protocol::UDP as u16, layer);
    }

    /// Create a new UDP socket
    pub fn create_socket(&self) -> Arc<UdpSocket> {
        let layer = self
            .self_weak
            .upgrade()
            .expect("udp layer is not initialized");
        UdpSocket::new(layer)
    }

    /// Allocate an ephemeral port
    pub fn allocate_port(&self) -> u16 {
        const EPHEMERAL_START: u16 = 49152;
        const EPHEMERAL_END: u16 = 65535;
        const EPHEMERAL_COUNT: usize = (EPHEMERAL_END - EPHEMERAL_START + 1) as usize;

        let mut next_port = self.next_ephemeral_port.lock();
        for _ in 0..EPHEMERAL_COUNT {
            let port = *next_port;
            *next_port = if port == EPHEMERAL_END {
                EPHEMERAL_START
            } else {
                port + 1
            };

            if !self.port_map.read().contains_key(&port) {
                return port;
            }
        }

        EPHEMERAL_START
    }

    /// Register a socket for a specific port
    ///
    /// # Arguments
    ///
    /// * `port` - UDP local port to register.
    /// * `socket` - Weak reference to the socket that owns the port.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the port was registered, or [`SocketError::AddressInUse`] if another live
    /// socket already owns the port.
    pub fn register_port(
        &self,
        port: u16,
        socket: alloc::sync::Weak<UdpSocket>,
    ) -> Result<(), SocketError> {
        let owner = socket.upgrade().ok_or(SocketError::InvalidArgument)?;
        let scope = owner.bound_interface.read().clone();
        let mut map = self.port_map.write();
        let bindings = map.entry(port).or_default();
        bindings.retain(|binding| binding.socket.strong_count() != 0);
        for existing in bindings.iter() {
            if existing.socket.ptr_eq(&socket) {
                return Ok(());
            }
            // A wildcard reservation conflicts with every interface; two
            // explicitly different NICs may both run DHCP on UDP port 68.
            if scope.is_none() || existing.interface.is_none() || scope == existing.interface {
                return Err(SocketError::AddressInUse);
            }
        }
        bindings.push(PortBinding {
            socket,
            interface: scope,
        });
        Ok(())
    }

    /// Release only this socket's reservation, preserving other NICs' bindings.
    pub fn unregister_socket(&self, port: u16, socket: &alloc::sync::Weak<UdpSocket>) {
        let mut map = self.port_map.write();
        if let Some(bindings) = map.get_mut(&port) {
            bindings.retain(|existing| {
                !existing.socket.ptr_eq(socket) && existing.socket.strong_count() != 0
            });
            if bindings.is_empty() {
                map.remove(&port);
            }
        }
    }

    pub fn find_socket(&self, port: u16) -> Option<Arc<UdpSocket>> {
        self.find_socket_on_interface(port, None)
    }

    fn find_socket_on_interface(
        &self,
        port: u16,
        interface: Option<&str>,
    ) -> Option<Arc<UdpSocket>> {
        // Never drop the last strong socket reference while holding port_map:
        // its destructor unregisters from this same map.
        self.port_map
            .read()
            .get(&port)?
            .iter()
            .filter(|binding| {
                binding.interface.is_none() || binding.interface.as_deref() == interface
            })
            .find_map(|binding| binding.socket.upgrade())
    }

    /// Configure a UDP socket (bind)
    pub fn configure_socket(
        &self,
        socket: Weak<UdpSocket>,
        config: &SocketConfig,
    ) -> Result<(), SocketError> {
        let port = config
            .get_u16("udp_local_port")
            .ok_or(SocketError::InvalidAddress)?;

        // Register the port
        self.register_port(port, socket)?;

        // TODO: Configure IP layer with local address
        Ok(())
    }

    /// Send a UDP datagram
    pub fn send_datagram(
        &self,
        socket: &UdpSocket,
        dest_ip: [u8; 4],
        dest_port: u16,
        data: Vec<u8>,
    ) -> Result<(), SocketError> {
        let binding = socket.binding_lock.lock();
        let bound_interface = socket.bound_interface.read().clone();
        let current = socket.local_addr.read().clone();
        let (bound_address, src_port) = match current {
            Some(SocketAddress::Inet(inet)) => (Some(inet.addr), inet.port),
            _ => {
                // Allocate ephemeral port for unbound socket
                let port = self.allocate_port();
                self.register_port(port, socket.self_weak.clone())?;
                *socket.local_addr.write() = Some(SocketAddress::Inet(Inet4SocketAddress::new(
                    [0, 0, 0, 0],
                    port,
                )));
                (None, port)
            }
        };
        drop(binding);
        let network = self.network.get();
        let (src_ip_bytes, selected_interface) = select_local_endpoint(
            network.as_deref(),
            bound_interface.as_deref(),
            bound_address,
            dest_ip,
        );

        let total_length = (8 + data.len()) as u16;

        if dest_ip[0] == 127 {
            let data_len = data.len() as u64;
            {
                let mut stats = self.stats.write();
                stats.packets_sent += 1;
                stats.bytes_sent += (8 + data_len) as u64;
            }
            self.receive_datagram(
                Ipv4Address::new(
                    src_ip_bytes[0],
                    src_ip_bytes[1],
                    src_ip_bytes[2],
                    src_ip_bytes[3],
                ),
                src_port,
                dest_port,
                data,
            );
            return Ok(());
        }

        let mut header = UdpHeader::new(src_port, dest_port, total_length);

        header.checksum = header.calculate_checksum(src_ip_bytes, dest_ip, &data);

        let mut udp_packet = Vec::with_capacity(8 + data.len());
        udp_packet.extend_from_slice(&header.to_bytes());
        udp_packet.extend_from_slice(&data);

        let mut ip_context = LayerContext::new();
        ip_context.set("ip_src", &src_ip_bytes);
        ip_context.set("ip_dst", &dest_ip);
        ip_context.set("ip_protocol", &[17]);
        if let Some(interface) = selected_interface.as_deref() {
            ip_context.set("interface", interface.as_bytes());
        }

        if LOG_UDP_PACKET_TRACE {
            println!(
                "[UDP] Send: {} bytes (src port: {}, dst: {}.{}.{}.{})",
                udp_packet.len(),
                src_port,
                dest_ip[0],
                dest_ip[1],
                dest_ip[2],
                dest_ip[3]
            );
        }

        if let Some(ip_layer) = network.as_ref().and_then(|network| network.get_layer("ip")) {
            match ip_layer.send(&udp_packet, &ip_context, &[]) {
                Ok(()) | Err(SocketError::WouldBlock) => {}
                Err(err) => return Err(err),
            }
        }

        let mut stats = self.stats.write();
        stats.packets_sent += 1;
        stats.bytes_sent += udp_packet.len() as u64;

        Ok(())
    }

    /// Receive a UDP datagram when its incoming interface is unknown.
    ///
    /// # Arguments
    ///
    /// * `src_ip` - Source IPv4 address.
    /// * `src_port` - Source UDP port.
    /// * `dst_port` - Destination UDP port.
    /// * `data` - Datagram payload.
    ///
    /// # Returns
    ///
    /// This method does not return a value.
    pub fn receive_datagram(
        &self,
        src_ip: Ipv4Address,
        src_port: u16,
        dst_port: u16,
        data: Vec<u8>,
    ) {
        self.receive_datagram_on_interface(src_ip, src_port, dst_port, data, None);
    }

    /// Receive a UDP datagram on a known network interface.
    ///
    /// # Arguments
    ///
    /// * `src_ip` - Source IPv4 address.
    /// * `src_port` - Source UDP port.
    /// * `dst_port` - Destination UDP port.
    /// * `data` - Datagram payload.
    /// * `interface` - Interface on which the datagram arrived, when known.
    ///
    /// # Returns
    ///
    /// This method does not return a value.
    pub fn receive_datagram_on_interface(
        &self,
        src_ip: Ipv4Address,
        src_port: u16,
        dst_port: u16,
        data: Vec<u8>,
        interface: Option<&str>,
    ) {
        let mut stats = self.stats.write();
        stats.packets_received += 1;
        stats.bytes_received += (8 + data.len()) as u64;

        if let Some(socket) = self.find_socket_on_interface(dst_port, interface)
            && socket.accepts_interface(interface)
        {
            socket.deliver_datagram(data);
            let mut remote_lock = socket.remote_addr.write();
            if remote_lock.is_none() {
                *remote_lock = Some(SocketAddress::Inet(Inet4SocketAddress::new(
                    src_ip.0, src_port,
                )));
            }
        }
    }
}

impl NetworkLayer for UdpLayer {
    fn register_protocol(&self, _proto_num: u16, _handler: Arc<dyn NetworkLayer>) {
        // UDP is typically a leaf protocol
    }

    fn send(
        &self,
        _packet: &[u8],
        _context: &LayerContext,
        _next_layers: &[Arc<dyn NetworkLayer>],
    ) -> Result<(), SocketError> {
        // UDP send is handled through send_datagram method
        Ok(())
    }

    fn receive(&self, packet: &[u8], context: Option<&LayerContext>) -> Result<(), SocketError> {
        let mut src_ip = Ipv4Address::new(0, 0, 0, 0);
        let mut dst_ip = Ipv4Address::new(0, 0, 0, 0);
        let mut interface = None;
        if let Some(ctx) = context {
            if let Some(raw) = ctx.get("ip_src") {
                if raw.len() >= 4 {
                    src_ip = Ipv4Address::new(raw[0], raw[1], raw[2], raw[3]);
                }
            }
            if let Some(raw) = ctx.get("ip_dst") {
                if raw.len() >= 4 {
                    dst_ip = Ipv4Address::new(raw[0], raw[1], raw[2], raw[3]);
                }
            }
            interface = ctx
                .get("interface")
                .and_then(|raw| core::str::from_utf8(raw).ok());
        }
        self.receive_packet_on_interface(src_ip, dst_ip, packet, interface)
    }

    fn name(&self) -> &'static str {
        "UDP"
    }

    fn stats(&self) -> NetworkLayerStats {
        self.stats.read().clone()
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

impl UdpLayer {
    /// Receive a UDP packet when its incoming interface is unknown.
    ///
    /// # Arguments
    ///
    /// * `src_ip` - Source IPv4 address.
    /// * `dst_ip` - Destination IPv4 address.
    /// * `packet` - Complete UDP packet, including its header.
    ///
    /// # Returns
    ///
    /// `Ok(())` after validation and dispatch, or a socket error if malformed.
    pub fn receive_packet(
        &self,
        src_ip: Ipv4Address,
        _dst_ip: Ipv4Address,
        packet: &[u8],
    ) -> Result<(), SocketError> {
        self.receive_packet_on_interface(src_ip, _dst_ip, packet, None)
    }

    /// Receive and dispatch a UDP packet from a known network interface.
    ///
    /// # Arguments
    ///
    /// * `src_ip` - Source IPv4 address.
    /// * `dst_ip` - Destination IPv4 address.
    /// * `packet` - Complete UDP packet, including its header.
    /// * `interface` - Interface on which the packet arrived, when known.
    ///
    /// # Returns
    ///
    /// `Ok(())` after the packet is validated and dispatched, or a socket error
    /// if the packet is malformed.
    pub fn receive_packet_on_interface(
        &self,
        src_ip: Ipv4Address,
        _dst_ip: Ipv4Address,
        packet: &[u8],
        interface: Option<&str>,
    ) -> Result<(), SocketError> {
        if packet.len() < 8 {
            return Err(SocketError::InvalidPacket);
        }

        // Parse UDP header
        let header = UdpHeader::from_bytes(&packet[..8]).ok_or(SocketError::InvalidPacket)?;

        let data_offset = header.length as usize;
        if data_offset < 8 || data_offset > packet.len() {
            return Err(SocketError::InvalidPacket);
        }

        let data = &packet[8..data_offset];

        // Receive the datagram
        self.receive_datagram_on_interface(
            src_ip,
            header.src_port,
            header.dst_port,
            data.to_vec(),
            interface,
        );

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn readiness_subscription_initializes_receive_waker_and_tracks_delivery() {
        let socket = UdpSocket::new(UdpLayer::new());
        let waiter = Arc::new(crate::sync::Waker::new_interruptible("udp-readiness"));
        let mut registrations = socket
            .subscribe_readiness(
                crate::object::capability::selectable::ReadyInterest::read(),
                &waiter,
            )
            .unwrap();
        assert_eq!(registrations.len(), 1);
        assert!(socket.recv_waker.lock().is_some());

        let generation = registrations[0].generation();
        socket.deliver_datagram(b"ready".to_vec());
        assert!(registrations[0].generation() > generation);
    }

    #[test_case]
    fn connected_udp_can_send_without_a_destination() {
        let layer = UdpLayer::new();
        let client = UdpSocket::new(layer.clone());
        let server = UdpSocket::new(layer.clone());
        assert_eq!(
            client.sendto(b"query", &SocketAddress::Unspecified, 0),
            Err(SocketError::NotConnected)
        );
        for socket in [&client, &server] {
            socket
                .bind(&SocketAddress::Inet(Inet4SocketAddress::new(
                    [127, 0, 0, 1],
                    0,
                )))
                .unwrap();
            socket.set_nonblocking(true);
        }
        let server_addr = server.getsockname().unwrap();
        client.connect(&server_addr).unwrap();
        assert_eq!(
            client.sendto(b"query", &SocketAddress::Unspecified, 0),
            Ok(5)
        );
        let mut buffer = [0u8; 16];
        let (count, source) = server.recvfrom(&mut buffer, 0).unwrap();
        assert_eq!(&buffer[..count], b"query");
        assert_eq!(source, client.getsockname().unwrap());
        assert_eq!(server.sendto(b"answer", &source, 0), Ok(6));
        let (count, source) = client.recvfrom(&mut buffer, 0).unwrap();
        assert_eq!(&buffer[..count], b"answer");
        assert_eq!(source, server_addr);
    }

    #[test_case]
    fn test_udp_header_creation() {
        let header = UdpHeader::new(1234, 5678, 100);

        let src_port = unsafe { core::ptr::addr_of!(header.src_port).read_unaligned() };
        let dst_port = unsafe { core::ptr::addr_of!(header.dst_port).read_unaligned() };
        let length = unsafe { core::ptr::addr_of!(header.length).read_unaligned() };
        assert_eq!(src_port, 1234);
        assert_eq!(dst_port, 5678);
        assert_eq!(length, 100);
    }

    #[test_case]
    fn test_udp_header_serialization() {
        let header = UdpHeader::new(1234, 5678, 100);
        let bytes = header.to_bytes();

        assert_eq!(bytes.len(), 8);
        assert_eq!(u16::from_be_bytes([bytes[0], bytes[1]]), 1234);
        assert_eq!(u16::from_be_bytes([bytes[2], bytes[3]]), 5678);
        assert_eq!(u16::from_be_bytes([bytes[4], bytes[5]]), 100);
    }

    #[test_case]
    fn test_udp_header_parsing() {
        let mut bytes = [0u8; 8];
        bytes[0..2].copy_from_slice(&1234u16.to_be_bytes());
        bytes[2..4].copy_from_slice(&5678u16.to_be_bytes());
        bytes[4..6].copy_from_slice(&100u16.to_be_bytes());
        bytes[6..8].copy_from_slice(&0xABCDu16.to_be_bytes());

        let header = UdpHeader::from_bytes(&bytes).unwrap();

        let src_port = unsafe { core::ptr::addr_of!(header.src_port).read_unaligned() };
        let dst_port = unsafe { core::ptr::addr_of!(header.dst_port).read_unaligned() };
        let length = unsafe { core::ptr::addr_of!(header.length).read_unaligned() };
        let checksum = unsafe { core::ptr::addr_of!(header.checksum).read_unaligned() };
        assert_eq!(src_port, 1234);
        assert_eq!(dst_port, 5678);
        assert_eq!(length, 100);
        assert_eq!(checksum, 0xABCD);
    }

    #[test_case]
    fn test_udp_checksum() {
        let src_ip = [192, 168, 1, 100];
        let dst_ip = [192, 168, 1, 1];
        let data = b"test";

        let mut header = UdpHeader::new(1234, 5678, (8 + data.len()) as u16);
        header.checksum = header.calculate_checksum(src_ip, dst_ip, data);

        // Just verify that checksum calculation runs without panicking
        let checksum = unsafe { core::ptr::addr_of!(header.checksum).read_unaligned() };
        assert_ne!(checksum, 0);
    }

    #[test_case]
    fn test_udp_layer_creation() {
        let udp_layer = UdpLayer::new();

        // Test port allocation
        let port1 = udp_layer.allocate_port();
        let port2 = udp_layer.allocate_port();

        assert!(port1 >= 49152 && port1 <= 65535);
        assert!(port2 >= 49152 && port2 <= 65535);
        assert_ne!(port1, port2);
    }

    #[test_case]
    fn test_udp_bind_zero_allocates_ephemeral_port() {
        let udp_layer = UdpLayer::new();
        let socket = UdpSocket::new(udp_layer.clone());

        socket
            .bind(&SocketAddress::Inet(Inet4SocketAddress::new(
                [0, 0, 0, 0],
                0,
            )))
            .unwrap();

        let local = socket.getsockname().unwrap();
        let SocketAddress::Inet(inet) = local else {
            panic!("UDP socket should have an IPv4 local address");
        };

        assert!(inet.port >= 49152);
        assert!(udp_layer.find_socket(inet.port).is_some());
    }

    #[test_case]
    fn test_udp_register_port_rejects_live_duplicate() {
        let udp_layer = UdpLayer::new();
        let socket1 = UdpSocket::new(udp_layer.clone());
        let socket2 = UdpSocket::new(udp_layer.clone());

        udp_layer
            .register_port(53000, socket1.self_weak.clone())
            .unwrap();

        assert_eq!(
            udp_layer.register_port(53000, socket2.self_weak.clone()),
            Err(SocketError::AddressInUse)
        );
    }
    #[test_case]
    fn test_udp_dhcp_ports_are_scoped_to_interface() {
        let layer = UdpLayer::new();
        let wired = UdpSocket::new(layer.clone());
        let wifi = UdpSocket::new(layer.clone());
        let wildcard = UdpSocket::new(layer.clone());
        *wired.bound_interface.write() = Some("eth0".into());
        *wifi.bound_interface.write() = Some("wlan0".into());
        layer.register_port(68, wired.self_weak.clone()).unwrap();
        layer.register_port(68, wifi.self_weak.clone()).unwrap();
        assert_eq!(
            layer.register_port(68, wildcard.self_weak.clone()),
            Err(SocketError::AddressInUse)
        );
        assert!(Arc::ptr_eq(
            &layer.find_socket_on_interface(68, Some("eth0")).unwrap(),
            &wired
        ));
        assert!(Arc::ptr_eq(
            &layer.find_socket_on_interface(68, Some("wlan0")).unwrap(),
            &wifi
        ));
        assert!(layer.find_socket_on_interface(68, None).is_none());
        layer.unregister_socket(68, &wired.self_weak);
        assert!(layer.find_socket_on_interface(68, Some("wlan0")).is_some());
        assert!(layer.find_socket_on_interface(68, Some("eth0")).is_none());
    }
}
