//! Network functionality for Scarlet
//!
//! This module provides network capabilities including sockets and protocol stacks.
//! It follows the existing patterns established by VfsManager and DeviceManager.
//!
//! # Architecture
//!
//! - **SocketObject**: KernelObject type representing network endpoints
//! - **NetworkManager**: Global manager handling socket lifecycle and connections
//! - **Socket Implementations**: Provided by ABI modules (Linux, xv6, etc.)
//!
//! # Design Philosophy
//!
//! Scarlet's core provides only abstract socket infrastructure. Specific socket
//! implementations (Unix domain sockets, TCP/IP, etc.) are delegated to ABI modules.
//! This maintains Scarlet's OS-agnostic nature while allowing each ABI to provide
//! the socket semantics expected by its applications.
//!
//! # Usage
//!
//! ABI modules implement SocketObject trait and register socket implementations
//! with the NetworkManager.

use crate::fs::vfs_v2::{core::VfsNode, manager::VfsManager};
use crate::fs::{FileSystemError, FileSystemErrorKind, FileType};
use crate::sync::{IrqRwSpinLock, Mutex, Once};
use alloc::{
    collections::BTreeMap,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicUsize, Ordering};
pub mod arp;
pub mod config;
pub mod ethernet;
pub mod ethernet_interface;
pub mod forward;
pub mod icmp;
pub mod ip;
pub mod ipv4;
pub mod ipv6;
pub mod link;
pub mod local;
pub mod packet;
pub(crate) mod profile;
pub mod protocol_stack;
pub mod receive;
pub mod socket;
pub mod syscall;
pub mod tcp;
pub mod traffic;
pub mod traffic_policy;
pub mod udp;
pub mod veth;
#[cfg(all(test, target_arch = "riscv64"))]
pub mod virtio_net_tests;

// Re-export commonly used types
pub use protocol_stack::{
    LayerContext, NetworkLayer, NetworkLayerStats, ProtocolStack, ProtocolStackManager,
    ProtocolStackStats, SocketConfig,
};
pub use socket::{
    Inet4SocketAddress,
    Inet6SocketAddress,
    LocalSocketAddress,
    ShutdownHow,
    SocketAddress,
    SocketControl,
    SocketDomain,
    SocketError,
    SocketObject,
    SocketProtocol,
    SocketState,
    SocketType,
    UnixSocketAddress, // Keep for backwards compatibility
};

use crate::device::network::{DevicePacket, MacAddress};
use crate::network::arp::ArpCacheEntry;
use crate::network::ipv4::Ipv4Address;
use crate::object::KernelObject;
use crate::println;

const LOG_IPV4_PACKET_TRACE: bool = false;
/// Temporary admission failure: the packet was not queued or submitted.
/// Keep this distinct from link loss and deferred, already-queued ARP traffic.
pub const TX_QUEUE_FULL: &str = "network: transmit queue full";

/// Unique socket identifier
pub type SocketId = usize;

/// Socket factory function type
///
/// ABI modules register socket factories for their specific implementations
pub type SocketFactory =
    fn(SocketType, SocketProtocol) -> Result<Arc<dyn SocketObject>, SocketError>;

/// Interface statistics
#[derive(Debug, Clone, Default)]
pub struct InterfaceStats {
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub drops: u64,
    pub errors: u64,
}

/// Network configuration
#[derive(Debug, Clone)]
pub struct NetworkConfig {
    pub default_gateway: Option<Ipv4Address>,
    pub gateway_mac: Option<MacAddress>,
    pub subnet_mask: Ipv4Address,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            default_gateway: None,
            gateway_mac: None,
            subnet_mask: Ipv4Address::new(0, 0, 0, 0),
        }
    }
}

/// Network interface trait
pub trait NetworkInterface: Send + Sync {
    /// Get the stable interface name.
    ///
    /// # Returns
    ///
    /// The interface name used by routing and configuration APIs.
    fn name(&self) -> &str;

    /// Get the interface MAC address.
    ///
    /// # Returns
    ///
    /// The current link-layer address.
    fn mac_address(&self) -> MacAddress;

    /// Carrier usable for data traffic; unknown devices must opt in explicitly.
    fn link_state(&self) -> u8 {
        scarlet_abi::network::LINK_UNKNOWN
    }
    fn link_epoch(&self) -> u64 {
        0
    }
    fn link_kind(&self) -> u8 {
        scarlet_abi::network::LINK_KIND_ETHERNET
    }
    fn mtu(&self) -> u32 {
        1500
    }

    fn link_observation(&self) -> crate::device::network::LinkObservation {
        crate::device::network::LinkObservation {
            mac: self.mac_address(),
            state: self.link_state(),
            kind: self.link_kind(),
            mtu: self.mtu(),
            epoch: self.link_epoch(),
        }
    }
    /// None is an unversioned wired link; Err means the controlled port is shut.
    fn packet_token(&self) -> Result<Option<(u64, u64)>, &'static str> {
        Ok(None)
    }
    /// Ingress token may admit control frames while ordinary data is blocked.
    /// The interface must classify and enforce again before stack delivery.
    fn receive_token(&self) -> Result<Option<(u64, u64)>, &'static str> {
        self.packet_token()
    }
    fn receive_dropped(&self, _packet: &DevicePacket) {}
    fn prepare_receive(&self, _packet: &mut DevicePacket) -> bool {
        true
    }
    fn receive_packet(&self, packet: &DevicePacket) {
        if packet.link_token.is_none() {
            get_network_manager().deliver_received_packet(self.name(), packet);
        }
    }
    fn supports_packet_retirement(&self) -> bool {
        false
    }
    fn retire_packets(&self) -> Result<(), &'static str> {
        Err("Packet retirement unsupported")
    }

    /// Close ordinary data queues during a key change within one association.
    /// Transports with a separate uncontrolled port may retain its EAPOL frames;
    /// connection teardown must still use `retire_packets` to retire everything.
    fn retire_data_packets(&self) -> Result<(), &'static str> {
        self.retire_packets()
    }

    /// Get the configured primary IPv4 address.
    ///
    /// # Returns
    ///
    /// The primary address, or `None` while the interface is unconfigured.
    fn ip_address(&self) -> Option<Ipv4Address>;

    /// Set the interface's primary IPv4 address cache.
    ///
    /// # Arguments
    ///
    /// * `ip` - Primary IPv4 address to cache on the interface.
    ///
    /// # Returns
    ///
    /// This method does not return a value.
    fn set_ip_address(&self, ip: Ipv4Address);

    /// Clear the interface's primary IPv4 address cache.
    ///
    /// # Returns
    ///
    /// This method does not return a value.
    fn clear_ip_address(&self);

    /// Send a link-layer packet.
    ///
    /// # Arguments
    ///
    /// * `packet` - Complete device packet to transmit.
    ///
    /// # Returns
    ///
    /// `Ok(())` after submission, or a driver error.
    fn send(&self, packet: DevicePacket) -> Result<(), &'static str>;

    /// Poll the interface for received packets.
    ///
    /// # Returns
    ///
    /// All currently available packets, or a driver error.
    fn poll(&self) -> Result<Vec<DevicePacket>, &'static str>;

    /// Read interface statistics.
    ///
    /// # Returns
    ///
    /// A snapshot of packet, byte, drop, and error counters.
    fn stats(&self) -> InterfaceStats;
}

/// `(filesystem identity, node identity)` of a socket inode.
type SocketNodeKey = (u64, u64);

/// One pathname binding published by [`NetworkManager::bind_socket_path`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocketPathBinding(SocketNodeKey);

/// A pathname socket owns its inode, like a Linux socket owns its path
/// reference: the retained node keeps its identity from being reused while
/// the binding exists, even after the name is unlinked.
struct PathBinding {
    socket: Weak<dyn SocketObject>,
    _node: Arc<dyn VfsNode>,
}

fn socket_node_key(node: &Arc<dyn VfsNode>) -> Result<SocketNodeKey, SocketError> {
    let filesystem = node
        .filesystem()
        .and_then(|filesystem| filesystem.upgrade())
        .ok_or(SocketError::InvalidAddress)?;
    Ok((filesystem.fs_id().get(), node.id()))
}

fn bind_error(error: FileSystemError) -> SocketError {
    match error.kind {
        FileSystemErrorKind::AlreadyExists => SocketError::AddressInUse,
        FileSystemErrorKind::PermissionDenied => SocketError::PermissionDenied,
        FileSystemErrorKind::NotSupported => SocketError::NotSupported,
        FileSystemErrorKind::NotFound | FileSystemErrorKind::NotADirectory => {
            SocketError::AddressNotAvailable
        }
        _ => SocketError::Other(error.message),
    }
}

/// Withdraw `socket`'s abstract `name` from the domain it was bound in,
/// which need not be the closing task's.
fn release_abstract_name(name: &str, socket: &dyn SocketObject) {
    if let Some(network) =
        local::LocalSocket::from_socket_object(socket).and_then(|local| local.name_network())
    {
        network.unregister_named_socket(name, socket);
    }
}

/// The filesystem view in which the current task names local sockets.
fn current_vfs() -> Option<Arc<VfsManager>> {
    crate::task::mytask()
        .and_then(|task| task.get_vfs())
        .or_else(crate::fs::vfs_v2::manager::get_global_vfs_manager_safe)
}

struct SocketReferences {
    count: usize,
    identity: u64,
    owner: crate::shield::identity::ActiveIdentity,
}

/// Network Manager - Global socket and connection manager
pub struct NetworkManager {
    /// Socket factories per domain (registered by ABI modules)
    socket_factories: IrqRwSpinLock<BTreeMap<SocketDomain, SocketFactory>>,

    /// Protocol stacks for network protocols (TCP/IP, UDP, etc.)
    protocol_stacks: protocol_stack::ProtocolStackManager,

    /// Protocol layers registry (shared instances like VFS filesystems)
    protocol_layers: IrqRwSpinLock<BTreeMap<String, Arc<dyn NetworkLayer>>>,

    /// Abstract local socket names (leading NUL -> socket).
    named_sockets: IrqRwSpinLock<BTreeMap<String, Weak<dyn SocketObject>>>,

    /// Pathname local sockets, keyed by the socket inode's filesystem identity.
    path_bindings: IrqRwSpinLock<BTreeMap<SocketNodeKey, PathBinding>>,

    /// Serializes pathname binds, so replacing a stale inode cannot unlink a
    /// name another bind has just published.
    path_bind_order: Mutex<()>,

    /// Active socket connections by ID
    connections: IrqRwSpinLock<BTreeMap<SocketId, Weak<dyn SocketObject>>>,

    /// Reverse mapping: socket pointer address -> socket ID for O(1) lookups
    socket_to_id: IrqRwSpinLock<BTreeMap<usize, SocketId>>,

    /// Logical owning references carried by socket kernel objects.
    socket_handle_references: IrqRwSpinLock<BTreeMap<usize, SocketReferences>>,

    /// Next socket ID counter
    next_socket_id: AtomicUsize,

    /// Registered network interfaces
    interfaces: IrqRwSpinLock<BTreeMap<String, Arc<dyn NetworkInterface>>>,

    /// Serializes registration/removal and incarnation-checked configuration.
    link_lifecycle: crate::sync::IrqSpinLock<link::LinkRegistry>,

    /// Default interface name
    default_interface: IrqRwSpinLock<Option<String>>,

    /// ARP cache
    arp_cache: IrqRwSpinLock<BTreeMap<u32, ArpCacheEntry>>,

    /// Network configuration
    network_config: IrqRwSpinLock<NetworkConfig>,

    /// Named metering objects shared by management adapters and packet rules.
    traffic_meters: IrqRwSpinLock<BTreeMap<String, Arc<traffic_policy::Meter>>>,

    /// IPv4 forwarding and masquerade state.
    ipv4_forwarding: forward::Ipv4Forwarding,
}

impl NetworkManager {
    /// Create a new NetworkManager instance
    fn new() -> Self {
        Self {
            socket_factories: IrqRwSpinLock::new(BTreeMap::new()),
            protocol_stacks: protocol_stack::ProtocolStackManager::new(),
            protocol_layers: IrqRwSpinLock::new(BTreeMap::new()),
            named_sockets: IrqRwSpinLock::new(BTreeMap::new()),
            path_bindings: IrqRwSpinLock::new(BTreeMap::new()),
            path_bind_order: Mutex::new(()),
            connections: IrqRwSpinLock::new(BTreeMap::new()),
            socket_to_id: IrqRwSpinLock::new(BTreeMap::new()),
            socket_handle_references: IrqRwSpinLock::new(BTreeMap::new()),
            next_socket_id: AtomicUsize::new(1),
            interfaces: IrqRwSpinLock::new(BTreeMap::new()),
            link_lifecycle: crate::sync::IrqSpinLock::new(link::LinkRegistry::new()),
            default_interface: IrqRwSpinLock::new(None),
            arp_cache: IrqRwSpinLock::new(BTreeMap::new()),
            network_config: IrqRwSpinLock::new(NetworkConfig::default()),
            traffic_meters: IrqRwSpinLock::new(BTreeMap::new()),
            ipv4_forwarding: forward::Ipv4Forwarding::new(),
        }
    }

    /// IPv4 forwarding and masquerade state of this domain.
    pub fn ipv4_forwarding(&self) -> &forward::Ipv4Forwarding {
        &self.ipv4_forwarding
    }

    /// Get the global NetworkManager instance
    pub fn get_manager() -> &'static NetworkManager {
        Self::root()
    }

    /// The root network, which owns the system's interfaces.
    pub fn root() -> &'static Arc<NetworkManager> {
        GLOBAL_NETWORK_MANAGER.call_once(|| Arc::new(NetworkManager::new()))
    }

    /// Whether this is the root network, which owns the system's interfaces.
    pub fn is_root(self: &Arc<Self>) -> bool {
        Arc::ptr_eq(self, Self::root())
    }

    /// The network domain the current task acts in.
    ///
    /// # Returns
    ///
    /// The task's domain, `None` for a task without network, or the root
    /// network for kernel work outside task context.
    pub fn current() -> Option<Arc<NetworkManager>> {
        match crate::task::mytask() {
            Some(task) => task.network(),
            None => Some(Self::root().clone()),
        }
    }

    /// Create an isolated network domain.
    ///
    /// The domain has its own protocol layers, ports, routes and abstract
    /// local-socket names, and no interfaces: only loopback traffic reaches
    /// it until a link is attached.
    pub fn new_domain() -> Arc<NetworkManager> {
        let network = Arc::new(NetworkManager::new());
        network.init_protocol_layers();
        network
    }

    /// Initialize the root network and its protocol layers.
    pub fn init() -> &'static NetworkManager {
        let manager = Self::root();
        manager.init_protocol_layers();
        manager
    }

    /// Create this network's protocol layers and attach them to it.
    ///
    /// Initializes the layers in dependency order:
    /// 1. Ethernet (no dependencies)
    /// 2. IPv4, ARP (depend on Ethernet)
    /// 3. ICMP, UDP, TCP (depend on IPv4)
    pub fn init_protocol_layers(self: &Arc<Self>) {
        let manager = self;

        // Layer 1: Ethernet (no dependencies)
        crate::network::ethernet::EthernetLayer::init(manager);

        // Layer 2: IPv4 and ARP (depend on Ethernet)
        crate::network::ipv4::Ipv4Layer::init(manager);
        crate::network::arp::ArpLayer::init(manager);

        // Layer 3: ICMP, UDP, TCP (depend on IPv4)
        crate::network::icmp::IcmpLayer::init(manager);
        crate::network::udp::UdpLayer::init(manager);
        crate::network::tcp::TcpLayer::init(manager);
    }

    // ===================================================================
    // Interface Management
    // ===================================================================

    /// Register an interface with the network and protocol managers.
    ///
    /// # Arguments
    ///
    /// * `name` - Stable interface name.
    /// * `interface` - Interface implementation to register.
    ///
    /// # Returns
    ///
    /// `Ok(())` after registration, or an error if registration fails.
    pub fn register_interface(
        &self,
        name: &str,
        interface: Arc<dyn NetworkInterface>,
    ) -> Result<(), &'static str> {
        let mut links = self.link_lifecycle.lock();
        if name.is_empty()
            || name.len() >= 32
            || name.as_bytes().contains(&0)
            || name != interface.name()
        {
            return Err("Invalid network interface name");
        }
        if self.get_interface(name).is_some() {
            return Err("Interface already registered");
        }
        links.register(name)?;
        let mut default = self.default_interface.write();
        if default.is_none() {
            *default = Some(String::from(name));
        }

        let interface_clone = interface.clone();
        self.interfaces
            .write()
            .insert(String::from(name), interface);

        drop(default);
        self.configure_protocol_layers_with_interface(interface_clone);

        Ok(())
    }

    pub fn get_interface(&self, name: &str) -> Option<Arc<dyn NetworkInterface>> {
        self.interfaces.read().get(name).cloned()
    }

    /// Remove a registered network interface.
    ///
    /// Remove its IPv4 routes and ARP state. A configured interface with the
    /// best remaining default route becomes the fallback, or no default remains.
    ///
    /// # Arguments
    ///
    /// * `name` - Interface name to remove.
    ///
    /// # Returns
    ///
    /// The removed interface, or `None` when `name` was not registered.
    pub fn unregister_interface(&self, name: &str) -> Option<Arc<dyn NetworkInterface>> {
        let mut links = self.link_lifecycle.lock();
        let interface = self.get_interface(name)?;
        // Clear routing while the interface still exists, so default selection
        // and compatibility configuration are updated together.
        let _ = crate::network::config::clear_interface_ipv4(self, name);
        self.interfaces.write().remove(name);
        links.remove(name);
        if let Some(layer) = self.get_layer("ip")
            && let Some(ip) = layer.as_any().downcast_ref::<ipv4::Ipv4Layer>()
        {
            ip.set_traffic_policy(name, None);
        }
        if let Some(layer) = self.get_layer("ethernet")
            && let Some(ethernet) = layer.as_any().downcast_ref::<ethernet::EthernetLayer>()
        {
            ethernet.unregister_interface(name);
        }
        if self.default_interface_name().as_deref() == Some(name) {
            *self.default_interface.write() = None;
        }
        Some(interface)
    }

    pub fn get_default_interface(&self) -> Option<Arc<dyn NetworkInterface>> {
        self.default_interface
            .read()
            .as_ref()
            .and_then(|name| self.get_interface(name))
    }

    /// Select the interface preferred by otherwise-unbound sockets.
    ///
    /// Unknown interface names are ignored.
    ///
    /// # Arguments
    ///
    /// * `name` - Registered interface name to select.
    ///
    /// # Returns
    ///
    /// This method does not return a value.
    pub fn set_default_interface(&self, name: &str) {
        if self.get_interface(name).is_none() {
            return;
        }

        *self.default_interface.write() = Some(String::from(name));
        if let Some(ethernet_layer) = self.get_layer("ethernet")
            && let Some(ethernet) = ethernet_layer
                .as_any()
                .downcast_ref::<crate::network::ethernet::EthernetLayer>()
        {
            ethernet.set_default_interface(name);
        }
    }

    /// Get the name of the default network interface.
    ///
    /// # Returns
    ///
    /// The default interface name, or `None` if no interface is registered.
    pub fn default_interface_name(&self) -> Option<String> {
        self.default_interface.read().clone()
    }

    pub fn list_interfaces(&self) -> Vec<String> {
        self.interfaces.read().keys().cloned().collect()
    }

    // ===================================================================
    // Protocol Layer Configuration
    // ===================================================================

    fn configure_protocol_layers_with_interface(&self, interface: Arc<dyn NetworkInterface>) {
        let local_ip = interface.ip_address();
        let interface_name = interface.name();

        // Configure IP layer with local IP address
        if let Some(ip_layer) = self.get_layer("ip") {
            if let Some(ip) = ip_layer
                .as_any()
                .downcast_ref::<crate::network::ipv4::Ipv4Layer>()
            {
                if let Some(local_ip_addr) = local_ip {
                    ip.add_address(
                        interface_name,
                        crate::network::ipv4::Ipv4AddressInfo {
                            address: local_ip_addr,
                            netmask: crate::network::ipv4::Ipv4Address::new(255, 255, 255, 0),
                            broadcast: None,
                            is_primary: true,
                        },
                    );
                }
            }
        }
    }

    // ===================================================================
    // ARP Cache Management
    // ===================================================================

    pub fn arp_lookup(&self, ip: &Ipv4Address) -> Option<MacAddress> {
        let ip_u32 = u32::from_be_bytes(ip.as_bytes());
        let cache = self.arp_cache.read();
        cache.get(&ip_u32).and_then(|entry| {
            if entry.is_expired() {
                None
            } else {
                Some(MacAddress::new(entry.mac_address))
            }
        })
    }

    pub fn arp_cache_add(&self, ip: Ipv4Address, mac: MacAddress) {
        let ip_u32 = u32::from_be_bytes(ip.as_bytes());
        let mut cache = self.arp_cache.write();
        cache.insert(ip_u32, ArpCacheEntry::new(ip, *mac.as_bytes()));
    }

    pub fn send_arp_request(&self, target_ip: Ipv4Address) -> Result<(), &'static str> {
        let interface = self.get_default_interface().ok_or("No default interface")?;

        let local_ip = interface.ip_address().ok_or("Interface has no IP")?;
        let local_mac = interface.mac_address();

        let arp_request =
            crate::network::arp::ArpPacket::request(local_ip.as_bytes(), target_ip.as_bytes());

        let eth_header = crate::network::ethernet::EthernetHeader::new(
            [0xFF; 6],
            *local_mac.as_bytes(),
            crate::network::ethernet::ether_type::ARP,
        );

        let mut packet_data = Vec::new();
        packet_data.extend_from_slice(&eth_header.to_bytes());
        packet_data.extend_from_slice(&arp_request.to_bytes());

        let packet = DevicePacket::with_data(packet_data);
        interface.send(packet)
    }

    pub fn resolve_mac(&self, ip: Ipv4Address) -> Result<MacAddress, &'static str> {
        if let Some(mac) = self.arp_lookup(&ip) {
            return Ok(mac);
        }
        self.send_arp_request(ip)?;
        Err("MAC not in cache, ARP request sent")
    }

    // ===================================================================
    // Network Configuration
    // ===================================================================

    pub fn get_config(&self) -> NetworkConfig {
        self.network_config.read().clone()
    }

    pub fn set_config(&self, config: NetworkConfig) {
        *self.network_config.write() = config;
    }

    pub fn set_default_gateway(&self, gateway: Ipv4Address) {
        self.network_config.write().default_gateway = Some(gateway);
        self.network_config.write().gateway_mac = None;

        // Add default route to Ipv4Layer's routing table
        if let Some(default_iface) = self.get_default_interface() {
            if let Some(ip_layer) = self.get_layer("ip") {
                if let Some(ipv4) = ip_layer
                    .as_any()
                    .downcast_ref::<crate::network::ipv4::Ipv4Layer>()
                {
                    ipv4.set_default_gateway(gateway, default_iface.name());
                }
            }
        }
    }

    /// Set or clear the default gateway for one interface.
    ///
    /// # Arguments
    ///
    /// * `interface` - Interface that owns the default route.
    /// * `gateway` - Gateway to install, or `None` to remove the route.
    /// * `metric` - Route metric; lower values are preferred.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the interface and IPv4 layer exist, otherwise an error.
    pub fn set_default_gateway_for_interface(
        &self,
        interface: &str,
        gateway: Option<Ipv4Address>,
        metric: u32,
    ) -> Result<(), &'static str> {
        if self.get_interface(interface).is_none() {
            return Err("Network interface not found");
        }

        let ip_layer = self.get_layer("ip").ok_or("IPv4 layer not initialized")?;
        let ipv4 = ip_layer
            .as_any()
            .downcast_ref::<crate::network::ipv4::Ipv4Layer>()
            .ok_or("IPv4 layer type mismatch")?;

        if let Some(gateway) = gateway {
            ipv4.set_default_gateway_for_interface(gateway, interface, metric);
        } else {
            ipv4.clear_default_gateway_for_interface(interface);
        }

        if self.default_interface_name().as_deref() == Some(interface) {
            let mut config = self.network_config.write();
            config.default_gateway = gateway;
            config.gateway_mac = None;
        }
        Ok(())
    }

    pub fn get_default_gateway(&self) -> Option<Ipv4Address> {
        self.network_config.read().default_gateway
    }

    pub fn handle_received_packet(&self, interface_name: &str, packet: &DevicePacket) {
        if let Some(interface) = self.get_interface(interface_name) {
            interface.receive_packet(packet);
        }
    }

    /// Dispatch after the ingress interface has admitted this packet incarnation.
    pub(crate) fn deliver_received_packet(&self, interface_name: &str, packet: &DevicePacket) {
        // Includes IPv4/TCP processing and synchronous responses; TCP is nested.
        let _profile = profile::begin(profile::Stage::StackDispatch, packet.len, 0);
        if packet.len < 14 || packet.len > packet.data.len() {
            return;
        }

        let eth_type = u16::from_be_bytes([packet.data[12], packet.data[13]]);
        // println!(
        //     "[net] recv frame len={} eth_type=0x{:04X}",
        //     packet.len,
        //     eth_type
        // );
        match eth_type {
            0x0806 => self.handle_arp_packet(interface_name, packet),
            0x0800 => self.handle_ipv4_packet(interface_name, packet),
            _ => {}
        }
    }

    fn handle_arp_packet(&self, interface_name: &str, packet: &DevicePacket) {
        if packet.len < 14 + 28 {
            return;
        }

        let arp_data = &packet.data[14..];
        if let Some(arp_layer) = self.get_layer("arp") {
            if let Some(arp) = arp_layer
                .as_any()
                .downcast_ref::<crate::network::arp::ArpLayer>()
            {
                let _ = arp.receive_packet_on_interface(arp_data, Some(interface_name));
            }
        }
    }

    fn handle_ipv4_packet(&self, interface_name: &str, packet: &DevicePacket) {
        if packet.len < 14 + 20 {
            return;
        }

        let ip_bytes = &packet.data[14..packet.len];
        let header = match crate::network::ipv4::Ipv4Header::from_bytes(ip_bytes) {
            Some(h) => h,
            None => return,
        };

        if LOG_IPV4_PACKET_TRACE {
            println!(
                "[IPv4] Recv frame: ip_len={} src={}.{}.{}.{} dst={}.{}.{}.{} proto={}",
                ip_bytes.len(),
                header.source_ip[0],
                header.source_ip[1],
                header.source_ip[2],
                header.source_ip[3],
                header.dest_ip[0],
                header.dest_ip[1],
                header.dest_ip[2],
                header.dest_ip[3],
                header.protocol
            );
        }

        let header_len = header.header_length();
        let total_length = usize::from(header.total_length);
        if ip_bytes.len() < header_len {
            return;
        }
        if total_length < header_len || total_length > ip_bytes.len() {
            return;
        }

        let payload = &ip_bytes[header_len..total_length];
        let protocol = header.protocol;

        if let Some(ip_layer) = self.get_layer("ip") {
            if let Some(ip) = ip_layer
                .as_any()
                .downcast_ref::<crate::network::ipv4::Ipv4Layer>()
            {
                if !ip.admit_traffic(interface_name, traffic::Direction::Receive, total_length) {
                    return;
                }
                // A unikernel is an end host: nothing in it can turn
                // forwarding on, so the router is not linked.
                #[cfg(not(feature = "unikernel"))]
                if forward::route_ingress(self, ip, &ip_bytes[..total_length]) {
                    return;
                }
                if let Some(handler) = ip.get_protocol_handler(protocol) {
                    let src_ip = crate::network::ipv4::Ipv4Address::from_bytes(header.source_ip);
                    let dst_ip = crate::network::ipv4::Ipv4Address::from_bytes(header.dest_ip);
                    let _ = match protocol {
                        crate::network::ipv4::protocol::ICMP => handler
                            .as_any()
                            .downcast_ref::<crate::network::icmp::IcmpLayer>()
                            .map(|icmp| icmp.receive_packet(payload, src_ip, dst_ip)),
                        crate::network::ipv4::protocol::TCP => handler
                            .as_any()
                            .downcast_ref::<crate::network::tcp::TcpLayer>()
                            .map(|tcp| tcp.receive_packet(src_ip, dst_ip, payload)),
                        crate::network::ipv4::protocol::UDP => handler
                            .as_any()
                            .downcast_ref::<crate::network::udp::UdpLayer>()
                            .map(|udp| {
                                udp.receive_packet_on_interface(
                                    src_ip,
                                    dst_ip,
                                    payload,
                                    Some(interface_name),
                                )
                            }),
                        _ => Some(handler.receive(payload, None)),
                    };
                }
            }
        }
    }

    // ===================================================================
    // Socket Management (existing behavior)
    // ===================================================================

    pub fn register_socket_factory(&self, domain: SocketDomain, factory: SocketFactory) {
        self.socket_factories.write().insert(domain, factory);
    }

    pub fn create_socket(
        &self,
        domain: SocketDomain,
        socket_type: SocketType,
        protocol: SocketProtocol,
    ) -> Result<KernelObject, SocketError> {
        let factories = self.socket_factories.read();
        if let Some(factory) = factories.get(&domain) {
            let socket = factory(socket_type, protocol)?;
            let socket_id = self.next_socket_id.fetch_add(1, Ordering::SeqCst);
            self.register_socket_with_id(socket_id, Arc::clone(&socket))?;
            return Ok(KernelObject::from_socket_object(socket));
        }
        drop(factories);

        if let Some(stack) = self.protocol_stacks.get_stack(domain) {
            let socket = stack.create_socket(socket_type, protocol)?;
            let socket_id = self.next_socket_id.fetch_add(1, Ordering::SeqCst);
            self.register_socket_with_id(socket_id, Arc::clone(&socket))?;
            return Ok(KernelObject::from_socket_object(socket));
        }

        Err(SocketError::NotSupported)
    }

    pub fn register_protocol_stack(&self, stack: Arc<dyn protocol_stack::ProtocolStack>) {
        self.protocol_stacks.register_stack(stack);
    }

    pub fn register_layer(&self, name: &str, layer: Arc<dyn NetworkLayer>) {
        self.protocol_layers.write().insert(name.to_string(), layer);
    }

    pub fn unregister_layer(&self, name: &str) -> Option<Arc<dyn NetworkLayer>> {
        self.protocol_layers.write().remove(name)
    }

    pub fn get_layer(&self, name: &str) -> Option<Arc<dyn NetworkLayer>> {
        self.protocol_layers.read().get(name).cloned()
    }

    pub fn list_layers(&self) -> Vec<String> {
        self.protocol_layers.read().keys().cloned().collect()
    }

    pub fn layer_count(&self) -> usize {
        self.protocol_layers.read().len()
    }

    pub fn has_layer(&self, name: &str) -> bool {
        self.protocol_layers.read().contains_key(name)
    }

    /// Register an abstract local socket name.
    ///
    /// # Arguments
    ///
    /// * `name` - Registry name: the abstract name after a leading NUL.
    ///   Pathname sockets are bound to inodes with [`Self::bind_socket_path`].
    /// * `socket` - Socket that owns the name.
    ///
    /// # Returns
    ///
    /// `AddressInUse` if a live socket owns the name, or `InvalidAddress`
    /// for a pathname.
    pub fn register_named_socket(
        &self,
        name: &str,
        socket: Arc<dyn SocketObject>,
    ) -> Result<(), SocketError> {
        if !name.starts_with('\0') {
            return Err(SocketError::InvalidAddress);
        }
        let mut sockets = self.named_sockets.write();
        if let Some(weak_socket) = sockets.get(name) {
            if weak_socket.upgrade().is_some() {
                return Err(SocketError::AddressInUse);
            }
        }
        sockets.insert(name.into(), Arc::downgrade(&socket));
        Ok(())
    }

    pub fn lookup_named_socket(&self, name: &str) -> Result<Arc<dyn SocketObject>, SocketError> {
        let sockets = self.named_sockets.read();
        match sockets.get(name) {
            Some(weak_socket) => weak_socket.upgrade().ok_or(SocketError::ConnectionRefused),
            None => Err(SocketError::ConnectionRefused),
        }
    }

    /// Unregister a named socket when the caller still owns the registration.
    ///
    /// # Arguments
    ///
    /// * `name` - Registry name to remove.
    /// * `socket` - Socket requesting removal. A registration owned by another
    ///   socket is left intact.
    ///
    /// # Returns
    ///
    /// This function returns no value. A missing or differently owned
    /// registration is left unchanged.
    pub fn unregister_named_socket(&self, name: &str, socket: &dyn SocketObject) {
        let socket_ptr = socket as *const dyn SocketObject;
        let mut sockets = self.named_sockets.write();
        let owns_registration = sockets
            .get(name)
            .is_some_and(|registered| core::ptr::addr_eq(registered.as_ptr(), socket_ptr));
        if owns_registration {
            sockets.remove(name);
        }
    }

    /// Bind `socket` to a new socket inode at `path`.
    ///
    /// The binding belongs to the inode, so each filesystem view reaches it
    /// only through a name for that inode, and an identical pathname in
    /// another view's filesystem names a different socket.
    ///
    /// # Arguments
    ///
    /// * `vfs` - Filesystem view that resolves `path`.
    /// * `path` - Pathname of the socket inode to create.
    /// * `socket` - Socket that owns the binding.
    /// * `replace_stale` - Replace an existing socket inode that no live
    ///   socket is bound to, instead of failing with `AddressInUse`.
    ///
    /// # Returns
    ///
    /// The published binding, `AddressInUse` if the name exists, or the
    /// filesystem's error mapped to a socket error.
    pub fn bind_socket_path(
        &self,
        vfs: &VfsManager,
        path: &str,
        socket: &Arc<dyn SocketObject>,
        replace_stale: bool,
    ) -> Result<SocketPathBinding, SocketError> {
        let _order = match self.path_bind_order.try_lock() {
            Some(guard) => guard,
            None if crate::sync::preemptible() => self.path_bind_order.lock(),
            None => return Err(SocketError::WouldBlock),
        };
        if replace_stale
            && let Ok((entry, _)) = vfs.resolve_path_with_options(
                path,
                &crate::fs::vfs_v2::PathResolutionOptions::no_follow(),
            )
        {
            let node = entry.node();
            let stale = matches!(node.file_type(), Ok(FileType::Socket(_)))
                && socket_node_key(&node).is_ok_and(|key| {
                    !self
                        .path_bindings
                        .read()
                        .get(&key)
                        .is_some_and(|binding| binding.socket.strong_count() > 0)
                });
            if stale {
                match vfs.remove(path) {
                    Ok(()) => {}
                    Err(error) if error.kind == FileSystemErrorKind::NotFound => {}
                    Err(error) => return Err(bind_error(error)),
                }
            }
        }

        let socket_id = self
            .get_socket_id(socket)
            .unwrap_or(crate::fs::UNBOUND_SOCKET_ID);
        let node = vfs
            .create_node_with_mode(
                path,
                FileType::Socket(crate::fs::SocketFileInfo { socket_id }),
                0o666,
            )
            .map_err(bind_error)?;
        let key = match socket_node_key(&node) {
            Ok(key) => key,
            Err(error) => {
                let _ = vfs.remove(path);
                return Err(error);
            }
        };
        // Every bound inode is retained, so a new inode's key is unused.
        let previous = self.path_bindings.write().insert(
            key,
            PathBinding {
                socket: Arc::downgrade(socket),
                _node: node,
            },
        );
        debug_assert!(previous.is_none(), "socket inode identity reused");
        drop(previous);
        Ok(SocketPathBinding(key))
    }

    /// Withdraw one binding published for `socket`, leaving any other
    /// binding of the socket intact.
    pub fn release_socket_path(&self, binding: SocketPathBinding, socket: &dyn SocketObject) {
        let socket_ptr = socket as *const dyn SocketObject;
        let removed = {
            let mut bindings = self.path_bindings.write();
            let owned = bindings
                .get(&binding.0)
                .is_some_and(|entry| core::ptr::addr_eq(entry.socket.as_ptr(), socket_ptr));
            if owned {
                bindings.remove(&binding.0)
            } else {
                None
            }
        };
        // Dropping a retained inode can release filesystem storage.
        drop(removed);
    }

    /// Find the socket bound to the inode that `path` names.
    ///
    /// # Arguments
    ///
    /// * `vfs` - Filesystem view that resolves `path`.
    /// * `path` - Pathname of a socket inode. Symbolic links are followed.
    ///
    /// # Returns
    ///
    /// `ConnectionRefused` if the name is missing, is not a socket, or has no
    /// live socket bound to it.
    pub fn lookup_socket_path(
        &self,
        vfs: &VfsManager,
        path: &str,
    ) -> Result<Arc<dyn SocketObject>, SocketError> {
        let (entry, _) = vfs
            .resolve_path(path)
            .map_err(|_| SocketError::ConnectionRefused)?;
        let node = entry.node();
        if !matches!(node.file_type(), Ok(FileType::Socket(_))) {
            return Err(SocketError::ConnectionRefused);
        }
        // Reaching a socket through its name writes to it, as on Linux.
        crate::shield::access::check(node.as_ref(), crate::shield::access::WRITE)
            .map_err(|_| SocketError::PermissionDenied)?;
        let key = socket_node_key(&node)?;
        self.path_bindings
            .read()
            .get(&key)
            .and_then(|binding| binding.socket.upgrade())
            .ok_or(SocketError::ConnectionRefused)
    }

    /// Release the pathname binding owned by `socket`, if any.
    ///
    /// The socket inode is not unlinked, as on Linux.
    pub fn unbind_socket_path(&self, socket: &dyn SocketObject) {
        let socket_ptr = socket as *const dyn SocketObject;
        let removed: Vec<PathBinding> = {
            let mut bindings = self.path_bindings.write();
            let keys: Vec<SocketNodeKey> = bindings
                .iter()
                .filter(|(_, binding)| core::ptr::addr_eq(binding.socket.as_ptr(), socket_ptr))
                .map(|(key, _)| *key)
                .collect();
            keys.iter().filter_map(|key| bindings.remove(key)).collect()
        };
        // Dropping a retained inode can release filesystem storage.
        drop(removed);
    }

    /// Find the socket named by a local address in the current task's view.
    ///
    /// # Arguments
    ///
    /// * `address` - Abstract name, or pathname resolved in the current
    ///   task's filesystem view.
    ///
    /// # Returns
    ///
    /// `ConnectionRefused` if no live socket owns the address.
    pub fn lookup_local_socket(
        &self,
        address: &LocalSocketAddress,
    ) -> Result<Arc<dyn SocketObject>, SocketError> {
        if address.is_abstract() {
            // Abstract names belong to the caller's network domain.
            let mut name = String::from("\0");
            name.push_str(address.path());
            return Self::current()
                .ok_or(SocketError::ConnectionRefused)?
                .lookup_named_socket(&name);
        }
        let vfs = current_vfs().ok_or(SocketError::ConnectionRefused)?;
        self.lookup_socket_path(&vfs, address.path())
    }

    /// Release the local address `name` owned by `socket`.
    ///
    /// # Arguments
    ///
    /// * `name` - Registry name the socket was bound with.
    /// * `socket` - Socket releasing its address. Another owner's binding is
    ///   left intact.
    pub fn release_local_name(&self, name: &str, socket: &dyn SocketObject) {
        if name.starts_with('\0') {
            release_abstract_name(name, socket);
        } else {
            self.unbind_socket_path(socket);
        }
    }

    /// Apply final handle-close side effects to a socket.
    ///
    /// This is separate from `Drop` because forced process exit can abandon an
    /// in-flight syscall's socket clone on a sibling kernel stack.
    ///
    /// # Arguments
    ///
    /// * `socket` - Socket whose owning handle is being closed.
    pub(crate) fn close_socket_handle(&self, socket: &Arc<dyn SocketObject>) {
        self.unregister_bound_socket_handle(socket);
        socket.close_handle();
        if let Some(socket_id) = self.get_socket_id(socket) {
            self.remove_socket(socket_id);
        }
    }

    /// Retain one logical owning reference to a socket.
    ///
    /// Temporary kernel `Arc` clones are deliberately not registered here.
    /// Owning references include handle-table slots, fork/dup copies, and
    /// handles queued for IPC transfer.
    ///
    /// # Arguments
    ///
    /// * `socket` - Socket receiving a logical owning reference.
    pub(crate) fn retain_socket_handle_reference(&self, socket: &Arc<dyn SocketObject>) {
        let socket_ptr = Arc::as_ptr(socket) as *const () as usize;
        let mut references = self.socket_handle_references.write();
        let entry = references
            .entry(socket_ptr)
            .or_insert_with(|| SocketReferences {
                count: 0,
                identity: self.next_socket_id.fetch_add(1, Ordering::Relaxed) as u64,
                owner: crate::task::mytask()
                    .map(|task| task.credentials.read().identity())
                    .unwrap_or(crate::shield::identity::ActiveIdentity {
                        principal: crate::shield::identity::Principal(u32::MAX),
                        group: crate::shield::identity::Group(u32::MAX),
                    }),
            });
        entry.count = entry
            .count
            .checked_add(1)
            .expect("socket handle reference count overflow");
    }

    /// Stable native identity and creator, shared by dup/fork/IPC owners.
    pub(crate) fn socket_handle_identity(
        &self,
        socket: &Arc<dyn SocketObject>,
    ) -> Option<(u64, crate::shield::identity::ActiveIdentity)> {
        let key = Arc::as_ptr(socket) as *const () as usize;
        self.socket_handle_references
            .read()
            .get(&key)
            .map(|entry| (entry.identity, entry.owner))
    }

    /// Release one logical owning reference and close the final socket owner.
    ///
    /// The count is removed before close side effects run, so socket teardown
    /// never occurs while the reference-count lock is held.
    ///
    /// # Arguments
    ///
    /// * `socket` - Socket losing a logical owning reference.
    pub(crate) fn release_socket_handle_reference(&self, socket: &Arc<dyn SocketObject>) {
        let socket_ptr = Arc::as_ptr(socket) as *const () as usize;
        let should_close = {
            let mut references = self.socket_handle_references.write();
            let Some(count) = references.get_mut(&socket_ptr) else {
                debug_assert!(false, "untracked socket handle reference released");
                return;
            };
            if count.count > 1 {
                count.count -= 1;
                false
            } else {
                references.remove(&socket_ptr);
                true
            }
        };

        if should_close {
            self.close_socket_handle(socket);
        }
    }

    /// Release the bound name owned by a socket during final handle close.
    ///
    /// Logical socket-reference tracking ensures this helper is reached only
    /// after inherited, duplicated, and IPC-queued owners have been released.
    ///
    /// # Arguments
    ///
    /// * `socket` - Socket whose handle-table entry is being discarded.
    pub(crate) fn unregister_bound_socket_handle(&self, socket: &Arc<dyn SocketObject>) {
        let state = socket.state();
        if matches!(state, SocketState::Bound | SocketState::Listening)
            && let Ok(SocketAddress::Local(address)) = socket.getsockname()
            && !address.path().is_empty()
        {
            if address.is_abstract() {
                let mut name = String::from("\0");
                name.push_str(address.path());
                release_abstract_name(&name, socket.as_ref());
            } else {
                self.unbind_socket_path(socket.as_ref());
            }
        }
    }

    pub fn get_socket(&self, socket_id: SocketId) -> Option<Arc<dyn SocketObject>> {
        self.connections
            .read()
            .get(&socket_id)
            .and_then(|socket| socket.upgrade())
    }

    pub fn register_socket_with_id(
        &self,
        socket_id: SocketId,
        socket: Arc<dyn SocketObject>,
    ) -> Result<(), SocketError> {
        let mut connections = self.connections.write();
        if let Some(existing) = connections.get(&socket_id) {
            if existing.upgrade().is_some() {
                return Err(SocketError::AddressInUse);
            }
            connections.remove(&socket_id);
        }
        let socket_ptr = Arc::as_ptr(&socket) as *const () as usize;
        connections.insert(socket_id, Arc::downgrade(&socket));
        drop(connections);
        self.socket_to_id.write().insert(socket_ptr, socket_id);
        Ok(())
    }

    pub fn remove_socket(&self, socket_id: SocketId) {
        let socket = self.connections.write().remove(&socket_id);
        if let Some(socket) = socket {
            let socket_ptr = socket.as_ptr() as *const () as usize;
            self.socket_to_id.write().remove(&socket_ptr);
        }
    }

    pub(crate) fn remove_socket_by_ptr(&self, socket_ptr: usize) {
        let socket_id = self.socket_to_id.write().remove(&socket_ptr);
        if let Some(socket_id) = socket_id {
            self.connections.write().remove(&socket_id);
        }
    }

    pub fn allocate_socket_id(
        &self,
        socket: Arc<dyn SocketObject>,
    ) -> Result<SocketId, SocketError> {
        let socket = socket;
        let start_id = self.next_socket_id.load(Ordering::SeqCst);
        let mut current_id = start_id;
        loop {
            match self.register_socket_with_id(current_id, Arc::clone(&socket)) {
                Ok(()) => {
                    let mut observed = self.next_socket_id.load(Ordering::SeqCst);
                    loop {
                        if observed > current_id {
                            break;
                        }
                        match self.next_socket_id.compare_exchange(
                            observed,
                            current_id.wrapping_add(1),
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(_) => break,
                            Err(actual) => {
                                if actual > current_id {
                                    break;
                                }
                                observed = actual;
                            }
                        }
                    }
                    return Ok(current_id);
                }
                Err(e) => {
                    let next_id = current_id.wrapping_add(1);
                    if next_id == start_id {
                        return Err(e);
                    }
                    current_id = next_id;
                }
            }
        }
    }

    pub fn get_socket_id(&self, socket: &Arc<dyn SocketObject>) -> Option<SocketId> {
        let socket_ptr = Arc::as_ptr(socket) as *const () as usize;
        self.socket_to_id.read().get(&socket_ptr).copied()
    }

    pub fn connection_count(&self) -> usize {
        self.connections
            .read()
            .values()
            .filter(|socket| socket.upgrade().is_some())
            .count()
    }

    pub fn named_socket_count(&self) -> usize {
        let sockets = self.named_sockets.read();
        sockets.values().filter(|s| s.upgrade().is_some()).count()
    }
}

/// Global network manager instance
static GLOBAL_NETWORK_MANAGER: Once<Arc<NetworkManager>> = Once::new();

/// Get the global network manager
pub fn get_network_manager() -> &'static NetworkManager {
    NetworkManager::get_manager()
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;

    use super::*;
    use crate::network::local::LocalSocket;

    #[test_case]
    fn unregister_named_socket_preserves_a_different_live_owner() {
        let manager = NetworkManager::new();
        let owner: Arc<dyn SocketObject> = Arc::new(LocalSocket::new(
            SocketType::Stream,
            SocketProtocol::Default,
        ));
        let duplicate: Arc<dyn SocketObject> = Arc::new(LocalSocket::new(
            SocketType::Stream,
            SocketProtocol::Default,
        ));
        let name = "\0named-socket-owner-test";

        manager
            .register_named_socket(name, Arc::clone(&owner))
            .unwrap();
        assert_eq!(
            manager.register_named_socket(name, Arc::clone(&duplicate)),
            Err(SocketError::AddressInUse)
        );

        manager.unregister_named_socket(name, duplicate.as_ref());
        let registered = manager.lookup_named_socket(name).unwrap();
        assert!(Arc::ptr_eq(&registered, &owner));

        manager.unregister_named_socket(name, owner.as_ref());
        assert!(matches!(
            manager.lookup_named_socket(name),
            Err(SocketError::ConnectionRefused)
        ));
    }

    fn stream_socket() -> Arc<dyn SocketObject> {
        Arc::new(LocalSocket::new(
            SocketType::Stream,
            SocketProtocol::Default,
        ))
    }

    #[test_case]
    fn abstract_registry_rejects_a_pathname() {
        let manager = NetworkManager::new();
        assert_eq!(
            manager.register_named_socket("/tmp/not-abstract", stream_socket()),
            Err(SocketError::InvalidAddress)
        );
    }

    #[test_case]
    fn the_same_pathname_in_two_views_names_two_sockets() {
        let manager = NetworkManager::new();
        let (left_view, right_view) = (VfsManager::new(), VfsManager::new());
        let (left, right) = (stream_socket(), stream_socket());
        let path = "/run-socket";

        manager
            .bind_socket_path(&left_view, path, &left, false)
            .unwrap();
        manager
            .bind_socket_path(&right_view, path, &right, false)
            .unwrap();

        assert!(Arc::ptr_eq(
            &manager.lookup_socket_path(&left_view, path).unwrap(),
            &left
        ));
        assert!(Arc::ptr_eq(
            &manager.lookup_socket_path(&right_view, path).unwrap(),
            &right
        ));

        manager.unbind_socket_path(left.as_ref());
        assert!(manager.lookup_socket_path(&left_view, path).is_err());
        assert!(Arc::ptr_eq(
            &manager.lookup_socket_path(&right_view, path).unwrap(),
            &right
        ));
    }

    #[test_case]
    fn a_shared_filesystem_reaches_one_socket_under_any_name() {
        let manager = NetworkManager::new();
        let shared = crate::fs::vfs_v2::drivers::tmpfs::TmpFS::new(0);
        let (left_view, right_view) = (VfsManager::new(), VfsManager::new());
        left_view.create_dir("/run").unwrap();
        left_view.mount(shared.clone(), "/run", 0).unwrap();
        right_view.create_dir("/srv").unwrap();
        right_view.mount(shared, "/srv", 0).unwrap();
        let socket = stream_socket();

        manager
            .bind_socket_path(&left_view, "/run/service", &socket, false)
            .unwrap();
        assert!(Arc::ptr_eq(
            &manager
                .lookup_socket_path(&right_view, "/srv/service")
                .unwrap(),
            &socket
        ));
        // The other view's pathname names nothing in this view.
        assert!(
            manager
                .lookup_socket_path(&right_view, "/run/service")
                .is_err()
        );
        manager.unbind_socket_path(socket.as_ref());
    }

    #[test_case]
    fn only_a_stale_socket_inode_is_replaced_on_request() {
        let manager = NetworkManager::new();
        let view = VfsManager::new();
        let path = "/restarted-service";
        let (first, second, third) = (stream_socket(), stream_socket(), stream_socket());

        manager
            .bind_socket_path(&view, path, &first, false)
            .unwrap();
        assert_eq!(
            manager.bind_socket_path(&view, path, &second, true),
            Err(SocketError::AddressInUse)
        );

        // The closed socket leaves its inode behind, as on Linux.
        manager.unbind_socket_path(first.as_ref());
        assert!(view.resolve_path(path).is_ok());
        assert_eq!(
            manager.bind_socket_path(&view, path, &second, false),
            Err(SocketError::AddressInUse)
        );
        manager
            .bind_socket_path(&view, path, &second, true)
            .unwrap();
        assert!(Arc::ptr_eq(
            &manager.lookup_socket_path(&view, path).unwrap(),
            &second
        ));

        // A regular file is never replaced.
        view.create_file("/regular", FileType::RegularFile).unwrap();
        assert_eq!(
            manager.bind_socket_path(&view, "/regular", &third, true),
            Err(SocketError::AddressInUse)
        );
        manager.unbind_socket_path(second.as_ref());
    }

    #[test_case]
    fn releasing_one_binding_keeps_the_socket_s_other_binding() {
        let manager = NetworkManager::new();
        let view = VfsManager::new();
        let socket = stream_socket();
        let first = manager
            .bind_socket_path(&view, "/first", &socket, false)
            .unwrap();
        manager
            .bind_socket_path(&view, "/second", &socket, false)
            .unwrap();

        manager.release_socket_path(first, socket.as_ref());
        assert!(manager.lookup_socket_path(&view, "/first").is_err());
        assert!(Arc::ptr_eq(
            &manager.lookup_socket_path(&view, "/second").unwrap(),
            &socket
        ));
        manager.unbind_socket_path(socket.as_ref());
        assert!(manager.lookup_socket_path(&view, "/second").is_err());
    }

    #[test_case]
    fn a_non_socket_name_refuses_connections() {
        let manager = NetworkManager::new();
        let view = VfsManager::new();
        view.create_file("/plain", FileType::RegularFile).unwrap();
        assert!(matches!(
            manager.lookup_socket_path(&view, "/plain"),
            Err(SocketError::ConnectionRefused)
        ));
        assert!(matches!(
            manager.lookup_socket_path(&view, "/missing"),
            Err(SocketError::ConnectionRefused)
        ));
    }

    #[test_case]
    fn connecting_by_pathname_requires_write_access_to_the_socket_inode() {
        use crate::shield::identity::{Identities, Principal};
        use crate::task::{Task, TaskType, clear_mock_current_task, set_mock_current_task};
        let manager = NetworkManager::new();
        let view = VfsManager::new();
        let socket: Arc<dyn SocketObject> = Arc::new(LocalSocket::new(
            SocketType::Stream,
            SocketProtocol::Default,
        ));
        let _binding = manager
            .bind_socket_path(&view, "/private.sock", &socket, false)
            .unwrap();
        view.chmod("/private.sock", 0o600).unwrap();

        let stranger = Arc::new(Task::new("socket-stranger".into(), 1, TaskType::User));
        stranger
            .credentials
            .write()
            .set_principals(Identities::all(Principal(4321)))
            .unwrap();
        stranger.credentials.write().set_authority(0, 0).unwrap();
        set_mock_current_task(stranger);
        let refused = manager.lookup_socket_path(&view, "/private.sock");
        clear_mock_current_task();
        assert!(matches!(refused, Err(SocketError::PermissionDenied)));

        view.chmod("/private.sock", 0o666).unwrap();
        let stranger = Arc::new(Task::new("socket-stranger".into(), 1, TaskType::User));
        stranger
            .credentials
            .write()
            .set_principals(Identities::all(Principal(4321)))
            .unwrap();
        stranger.credentials.write().set_authority(0, 0).unwrap();
        set_mock_current_task(stranger);
        let reached = manager.lookup_socket_path(&view, "/private.sock");
        clear_mock_current_task();
        assert!(Arc::ptr_eq(&reached.unwrap(), &socket));
    }

    fn tcp_layer_of(network: &NetworkManager) -> Arc<dyn NetworkLayer> {
        network.get_layer("tcp").unwrap()
    }

    #[test_case]
    fn network_domains_keep_loopback_ports_apart() {
        use crate::network::socket::{Inet4SocketAddress, SocketControl};
        let first = NetworkManager::new_domain();
        let second = NetworkManager::new_domain();
        assert!(!first.is_root() && !second.is_root());
        assert!(first.list_interfaces().is_empty());
        let first_layer = tcp_layer_of(&first);
        let first_tcp = first_layer
            .as_any()
            .downcast_ref::<tcp::TcpLayer>()
            .unwrap();
        let second_layer = tcp_layer_of(&second);
        let second_tcp = second_layer
            .as_any()
            .downcast_ref::<tcp::TcpLayer>()
            .unwrap();
        let address = SocketAddress::Inet(Inet4SocketAddress::new([127, 0, 0, 1], 24_682));

        let listener = first_tcp.create_socket();
        SocketControl::bind(listener.as_ref(), &address).unwrap();
        SocketControl::listen(listener.as_ref(), 4).unwrap();
        assert!(first_tcp.find_listening_socket(24_682).is_some());
        assert!(second_tcp.find_listening_socket(24_682).is_none());

        let client = first_tcp.create_socket();
        SocketControl::connect(client.as_ref(), &address).unwrap();
        assert!(SocketControl::accept(listener.as_ref()).is_ok());

        // The port is still free in the other domain.
        let other = second_tcp.create_socket();
        SocketControl::bind(other.as_ref(), &address).unwrap();
    }

    #[test_case]
    fn a_socket_keeps_its_network_domain_alive() {
        let domain = NetworkManager::new_domain();
        let udp_layer = domain.get_layer("udp").unwrap();
        let udp = udp_layer
            .as_any()
            .downcast_ref::<udp::UdpLayer>()
            .unwrap()
            .create_socket();
        let tcp_layer = tcp_layer_of(&domain);
        let tcp = tcp_layer
            .as_any()
            .downcast_ref::<tcp::TcpLayer>()
            .unwrap()
            .create_socket();
        drop((udp_layer, tcp_layer));
        let weak = Arc::downgrade(&domain);
        drop(domain);
        assert!(weak.upgrade().is_some());
        drop(udp);
        assert!(weak.upgrade().is_some());
        drop(tcp);
        // Nothing else retains a domain: no cycle through its layers.
        assert!(weak.upgrade().is_none());
    }

    #[test_case]
    fn a_task_given_no_network_reaches_none_and_passes_none_on() {
        use crate::task::{
            CloneFlags, Task, TaskType, clear_mock_current_task, set_mock_current_task,
        };
        let orphan = Task::new("netns-orphan".into(), 1, TaskType::User);
        assert!(orphan.network().is_none());
        let orphan = Arc::new(orphan);
        let address = LocalSocketAddress::from_abstract("netns-orphan-test").unwrap();
        let socket: Arc<dyn SocketObject> = Arc::new(LocalSocket::new(
            SocketType::Stream,
            SocketProtocol::Default,
        ));
        let view = VfsManager::new();
        set_mock_current_task(orphan.clone());
        let current = NetworkManager::current();
        let bound = local::bind_local_address(&socket, &address, &view, false);
        let looked_up = NetworkManager::root().lookup_local_socket(&address);
        clear_mock_current_task();
        assert!(current.is_none());
        assert_eq!(bound, Err(SocketError::AddressNotAvailable));
        assert!(looked_up.is_err());

        // Only an explicit grant gives a network, and children inherit it.
        orphan.set_network(NetworkManager::root().clone());
        let child = orphan.clone_task(CloneFlags::default()).unwrap();
        assert!(Arc::ptr_eq(
            &child.network().unwrap(),
            NetworkManager::root()
        ));
    }

    #[test_case]
    fn abstract_names_belong_to_the_binding_task_s_domain() {
        use crate::task::{Task, TaskType, clear_mock_current_task, set_mock_current_task};
        let domain = NetworkManager::new_domain();
        let inside = Arc::new(Task::new("netns-inside".into(), 1, TaskType::User));
        inside.set_network(domain.clone());
        let address = LocalSocketAddress::from_abstract("netns-abstract-test").unwrap();
        let name = "\0netns-abstract-test";
        let socket: Arc<dyn SocketObject> = Arc::new(LocalSocket::new(
            SocketType::Stream,
            SocketProtocol::Default,
        ));
        let view = VfsManager::new();

        set_mock_current_task(inside);
        let bound = local::bind_local_address(&socket, &address, &view, false);
        let found_inside = NetworkManager::root().lookup_local_socket(&address);
        clear_mock_current_task();
        bound.unwrap();
        assert!(Arc::ptr_eq(&found_inside.unwrap(), &socket));

        // Outside the domain the name does not exist, and it can be bound anew.
        assert!(
            NetworkManager::root()
                .lookup_local_socket(&address)
                .is_err()
        );
        assert!(NetworkManager::root().lookup_named_socket(name).is_err());

        // Closing from another domain withdraws the name from its own domain.
        NetworkManager::root().unregister_bound_socket_handle(&socket);
        assert!(domain.lookup_named_socket(name).is_err());
    }

    #[test_case]
    fn named_global_meter_is_shared_with_the_real_ipv4_admission_path() {
        let manager = NetworkManager::new();
        let ip = ipv4::Ipv4Layer::new();
        manager.register_layer("ip", ip.clone());
        manager.set_traffic_meter("globalAlert", 10).unwrap();
        assert_eq!(
            manager.set_interface_traffic_meter("missing", Some("globalAlert")),
            Err("Link removed")
        );
        manager
            .set_global_traffic_meter(Some("globalAlert"))
            .unwrap();
        assert!(ip.admit_traffic("any", traffic::Direction::Receive, 6));
        assert!(!ip.admit_traffic("any", traffic::Direction::Transmit, 5));
        assert_eq!(
            manager
                .traffic_meter("globalAlert")
                .unwrap()
                .snapshot()
                .remaining,
            0
        );
        manager.set_global_traffic_meter(None).unwrap();
        assert!(ip.admit_traffic("any", traffic::Direction::Transmit, 5));
        manager.remove_traffic_meter("globalAlert").unwrap();
        assert!(manager.traffic_meter("globalAlert").is_none());
    }
}
