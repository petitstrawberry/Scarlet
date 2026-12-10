//! ARP (Address Resolution Protocol)
//!
//! This module provides ARP implementation for resolving IP addresses to MAC addresses.
//! It implements the NetworkLayer trait and manages an ARP cache.

use crate::sync::{IrqRwSpinLock, IrqSpinLock};
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::network::ipv4::Ipv4Address;
use crate::network::packet::PacketBuffer;
use crate::network::protocol_stack::{LayerContext, NetworkLayer, NetworkLayerStats};
use crate::network::socket::SocketError;
use crate::println;

/// ARP operation types
pub mod operation {
    /// ARP request
    pub const REQUEST: u16 = 0x0001;
    /// ARP reply
    pub const REPLY: u16 = 0x0002;
}

/// Hardware type (Ethernet)
pub const HTYPE_ETHERNET: u16 = 0x0001;

/// Protocol type (IPv4)
pub const PTYPE_IPV4: u16 = 0x0800;

/// Hardware address length for Ethernet (6 bytes)
pub const HLEN_ETHERNET: u8 = 6;

/// Protocol address length for IPv4 (4 bytes)
pub const PLEN_IPV4: u8 = 4;

/// ARP packet header (28 bytes)
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct ArpPacket {
    /// Hardware type (e.g., Ethernet)
    pub htype: u16,
    /// Protocol type (e.g., IPv4)
    pub ptype: u16,
    /// Hardware address length
    pub hlen: u8,
    /// Protocol address length
    pub plen: u8,
    /// Operation (request/reply)
    pub operation: u16,
    /// Sender hardware address
    pub sender_mac: [u8; 6],
    /// Sender protocol address
    pub sender_ip: [u8; 4],
    /// Target hardware address (zeros in request)
    pub target_mac: [u8; 6],
    /// Target protocol address
    pub target_ip: [u8; 4],
}

impl ArpPacket {
    /// Create a new ARP packet
    pub fn new(operation: u16) -> Self {
        Self {
            htype: HTYPE_ETHERNET,
            ptype: PTYPE_IPV4,
            hlen: HLEN_ETHERNET,
            plen: PLEN_IPV4,
            operation,
            sender_mac: [0; 6],
            sender_ip: [0; 4],
            target_mac: [0; 6],
            target_ip: [0; 4],
        }
    }

    /// Create an ARP request
    pub fn request(sender_ip: [u8; 4], target_ip: [u8; 4]) -> Self {
        let mut packet = Self::new(operation::REQUEST);
        packet.sender_ip = sender_ip;
        packet.target_ip = target_ip;
        packet
    }

    /// Create an ARP reply
    ///
    /// # Arguments
    ///
    /// * `sender_mac` - Hardware address being advertised by the reply.
    /// * `sender_ip` - Protocol address being advertised by the reply.
    /// * `target_mac` - Hardware address of the host that sent the request.
    /// * `target_ip` - Protocol address of the host that sent the request.
    ///
    /// # Returns
    ///
    /// An ARP reply addressed to the requesting host.
    pub fn reply(
        sender_mac: [u8; 6],
        sender_ip: [u8; 4],
        target_mac: [u8; 6],
        target_ip: [u8; 4],
    ) -> Self {
        let mut packet = Self::new(operation::REPLY);
        packet.sender_mac = sender_mac;
        packet.sender_ip = sender_ip;
        packet.target_mac = target_mac;
        packet.target_ip = target_ip;
        packet
    }

    /// Serialize ARP packet to bytes
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(28);
        bytes.extend_from_slice(&self.htype.to_be_bytes());
        bytes.extend_from_slice(&self.ptype.to_be_bytes());
        bytes.push(self.hlen);
        bytes.push(self.plen);
        bytes.extend_from_slice(&self.operation.to_be_bytes());
        bytes.extend_from_slice(&self.sender_mac);
        bytes.extend_from_slice(&self.sender_ip);
        bytes.extend_from_slice(&self.target_mac);
        bytes.extend_from_slice(&self.target_ip);
        bytes
    }

    /// Parse ARP packet from bytes
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 28 {
            return None;
        }

        Some(Self {
            htype: u16::from_be_bytes([bytes[0], bytes[1]]),
            ptype: u16::from_be_bytes([bytes[2], bytes[3]]),
            hlen: bytes[4],
            plen: bytes[5],
            operation: u16::from_be_bytes([bytes[6], bytes[7]]),
            sender_mac: [
                bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13],
            ],
            sender_ip: [bytes[14], bytes[15], bytes[16], bytes[17]],
            target_mac: [
                bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
            ],
            target_ip: [bytes[24], bytes[25], bytes[26], bytes[27]],
        })
    }

    /// Check if this is an ARP request
    pub fn is_request(&self) -> bool {
        self.operation == operation::REQUEST
    }

    /// Check if this is an ARP reply
    pub fn is_reply(&self) -> bool {
        self.operation == operation::REPLY
    }
}

/// ARP cache entry
#[derive(Debug, Clone)]
pub struct ArpCacheEntry {
    /// IP address
    pub ip_address: Ipv4Address,
    /// MAC address
    pub mac_address: [u8; 6],
    /// Timestamp when entry was created
    pub timestamp: u64,
    /// Entry state
    pub state: ArpEntryState,
}

/// ARP entry state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArpEntryState {
    /// Entry is valid
    Valid,
    /// Entry is pending (waiting for ARP reply)
    Pending,
    /// Entry has expired
    Expired,
}

impl ArpCacheEntry {
    /// Create a new ARP cache entry
    pub fn new(ip_address: Ipv4Address, mac_address: [u8; 6]) -> Self {
        Self {
            ip_address,
            mac_address,
            timestamp: 0,
            state: ArpEntryState::Valid,
        }
    }

    /// Create a pending ARP cache entry
    pub fn pending(ip_address: Ipv4Address) -> Self {
        Self {
            ip_address,
            mac_address: [0; 6],
            timestamp: 0,
            state: ArpEntryState::Pending,
        }
    }

    /// Check if the ARP cache entry has expired
    /// An entry expires after 1 minute (60000 ticks) in the Valid state
    pub fn is_expired(&self) -> bool {
        // For now, check if state is Expired
        // In a real implementation, compare timestamp with current time
        self.state == ArpEntryState::Expired || self.state == ArpEntryState::Pending
    }
}

/// ARP cache entry with packet queue
#[derive(Debug)]
struct ArpPendingEntry {
    /// Cache entry
    entry: ArpCacheEntry,
    /// Packets waiting for this ARP resolution
    packet_queue: IrqSpinLock<Vec<PacketBuffer>>,
}

/// ARP cache key: (interface_name, IP as u32)
type ArpCacheKey = (alloc::string::String, u32);

/// ARP pending key: (interface_name, IP as u32)
type ArpPendingKey = (alloc::string::String, u32);

/// ARP layer
///
/// Manages ARP cache and handles ARP requests/replies.
/// Implements NetworkLayer trait for integration with protocol stack.
///
/// # Design
///
/// The ARP layer is fully interface-aware:
/// - Cache is per-interface: (interface, IP) -> MAC
/// - Each interface has its own ARP table
/// - MAC/IP addresses are obtained from EthernetLayer/Ipv4Layer
pub struct ArpLayer {
    /// ARP cache: (interface_name, IP) -> entry
    cache: IrqRwSpinLock<BTreeMap<ArpCacheKey, ArpCacheEntry>>,
    /// Pending ARP resolutions: (interface_name, IP) -> pending entry
    pending: IrqRwSpinLock<BTreeMap<ArpPendingKey, ArpPendingEntry>>,
    /// Packet timeout (in ticks)
    timeout_ticks: u64,
    /// Cache timeout (in ticks)
    cache_timeout: u64,
    /// Statistics
    stats: IrqRwSpinLock<NetworkLayerStats>,
    /// Counter for packet queueing
    packet_counter: AtomicU32,
    /// The network this layer belongs to
    network: crate::network::protocol_stack::LayerNetwork,
}

impl ArpLayer {
    /// Create a new ARP layer
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            cache: IrqRwSpinLock::new(BTreeMap::new()),
            pending: IrqRwSpinLock::new(BTreeMap::new()),
            timeout_ticks: 1000,  // 1 second
            cache_timeout: 60000, // 1 minute
            stats: IrqRwSpinLock::new(NetworkLayerStats::default()),
            packet_counter: AtomicU32::new(0),
            network: crate::network::protocol_stack::LayerNetwork::new(),
        })
    }

    /// Initialize and register the ARP layer with NetworkManager
    ///
    /// Registers with NetworkManager and registers itself with EthernetLayer
    /// for EtherType 0x0806 (ARP).
    ///
    /// # Panics
    ///
    /// Panics if EthernetLayer is not registered (must be initialized first).
    pub fn init(network_manager: &Arc<crate::network::NetworkManager>) {
        let layer = Self::new();
        layer.network.attach(network_manager);
        network_manager.register_layer("arp", layer.clone());

        // Register with Ethernet layer for ARP packets (EtherType 0x0806)
        let ethernet = network_manager
            .get_layer("ethernet")
            .expect("EthernetLayer must be initialized before ArpLayer");
        ethernet.register_protocol(crate::network::ethernet::ether_type::ARP, layer);
    }

    /// Get local MAC address for an interface from EthernetLayer
    fn get_local_mac_for_interface(&self, interface: &str) -> Option<[u8; 6]> {
        self.network
            .get()
            .and_then(|network| network.get_layer("ethernet"))
            .and_then(|eth| {
                eth.as_any()
                    .downcast_ref::<crate::network::ethernet::EthernetLayer>()
                    .and_then(|e| e.get_mac(interface).map(|m| *m.as_bytes()))
            })
    }

    /// Get local IP address for an interface from Ipv4Layer
    fn get_local_ip_for_interface(&self, interface: &str) -> Option<Ipv4Address> {
        self.network
            .get()
            .and_then(|network| network.get_layer("ip"))
            .and_then(|ip| {
                ip.as_any()
                    .downcast_ref::<crate::network::ipv4::Ipv4Layer>()
                    .and_then(|i| i.get_primary_ip(interface))
            })
    }

    /// Get default interface name from EthernetLayer
    fn get_default_interface(&self) -> Option<alloc::string::String> {
        self.network
            .get()
            .and_then(|network| network.get_layer("ethernet"))
            .and_then(|eth| {
                eth.as_any()
                    .downcast_ref::<crate::network::ethernet::EthernetLayer>()
                    .and_then(|e| e.get_default_interface())
            })
    }

    /// Look up MAC address for an IP on a specific interface
    pub fn lookup_on_interface(&self, interface: &str, ip_address: Ipv4Address) -> Option<[u8; 6]> {
        let cache = self.cache.read();
        let key = (
            alloc::string::String::from(interface),
            u32::from_be_bytes(ip_address.0),
        );

        cache.get(&key).and_then(|entry| {
            if entry.state == ArpEntryState::Valid {
                Some(entry.mac_address)
            } else {
                None
            }
        })
    }

    /// Look up MAC address for an IP (uses default interface)
    pub fn lookup(&self, ip_address: Ipv4Address) -> Option<[u8; 6]> {
        let interface = self.get_default_interface()?;
        self.lookup_on_interface(&interface, ip_address)
    }

    /// Add entry to ARP cache for a specific interface
    pub fn add_entry_on_interface(
        &self,
        interface: &str,
        ip_address: Ipv4Address,
        mac_address: [u8; 6],
    ) {
        let mut cache = self.cache.write();
        let key = (
            alloc::string::String::from(interface),
            u32::from_be_bytes(ip_address.0),
        );
        cache.insert(
            key,
            ArpCacheEntry {
                ip_address,
                mac_address,
                timestamp: self.get_timestamp(),
                state: ArpEntryState::Valid,
            },
        );
    }

    fn resolve_pending(
        &self,
        interface: &str,
        ip: Ipv4Address,
        mac: [u8; 6],
    ) -> Option<ArpPendingEntry> {
        let mut pending = self.pending.write();
        self.add_entry_on_interface(interface, ip, mac);
        pending.remove(&(
            alloc::string::String::from(interface),
            u32::from_be_bytes(ip.0),
        ))
    }

    /// Add entry to ARP cache (uses default interface)
    pub fn add_entry(&self, ip_address: Ipv4Address, mac_address: [u8; 6]) {
        if let Some(interface) = self.get_default_interface() {
            self.add_entry_on_interface(&interface, ip_address, mac_address);
        }
    }

    /// Discard cached neighbors and queued packets when a link is lost/replaced.
    pub fn clear_interface(&self, interface: &str) {
        // Same pending -> cache order as resolution and late TX admission.
        let mut pending = self.pending.write();
        self.cache.write().retain(|(name, _), _| name != interface);
        pending.retain(|(name, _), _| name != interface);
    }

    pub fn pending_packet_count(&self, interface: &str) -> usize {
        self.pending
            .read()
            .iter()
            .filter(|((name, _), _)| name == interface)
            .map(|(_, entry)| entry.packet_queue.lock().len())
            .sum()
    }

    /// Remove entry from ARP cache for a specific interface
    pub fn remove_entry_on_interface(&self, interface: &str, ip_address: Ipv4Address) {
        let mut cache = self.cache.write();
        let key = (
            alloc::string::String::from(interface),
            u32::from_be_bytes(ip_address.0),
        );
        cache.remove(&key);
    }

    /// Remove entry from ARP cache (uses default interface)
    pub fn remove_entry(&self, ip_address: Ipv4Address) {
        if let Some(interface) = self.get_default_interface() {
            self.remove_entry_on_interface(&interface, ip_address);
        }
    }

    /// Send ARP request
    ///
    /// # Arguments
    ///
    /// * `target_ip` - IP address to resolve
    /// * `context` - Layer context (may contain "interface" key)
    /// * `next_layers` - Layers to pass through (typically Ethernet)
    pub fn send_request(
        &self,
        target_ip: Ipv4Address,
        context: &LayerContext,
        next_layers: &[Arc<dyn NetworkLayer>],
    ) -> Result<(), SocketError> {
        // Get interface from context or use default
        let interface = context
            .get("interface")
            .and_then(|b| core::str::from_utf8(b).ok())
            .map(alloc::string::String::from)
            .or_else(|| self.get_default_interface())
            .ok_or(SocketError::NoRoute)?;

        // Get local MAC/IP for this interface
        let local_mac = self
            .get_local_mac_for_interface(&interface)
            .ok_or(SocketError::NoRoute)?;
        let local_ip = self
            .get_local_ip_for_interface(&interface)
            .unwrap_or(Ipv4Address::new(0, 0, 0, 0));

        // Create ARP request packet
        let mut arp_packet = ArpPacket::request(local_ip.0, target_ip.0);
        arp_packet.sender_mac = local_mac;

        let target_ip_bytes = target_ip.0;
        println!(
            "[ARP] Sending request for {}.{}.{}.{} via {}",
            target_ip_bytes[0],
            target_ip_bytes[1],
            target_ip_bytes[2],
            target_ip_bytes[3],
            interface
        );

        // Add to pending list (interface-aware key)
        let pending_key = (interface.clone(), u32::from_be_bytes(target_ip.0));
        let mut pending = self.pending.write();
        if self.lookup_on_interface(&interface, target_ip).is_some() {
            return Ok(());
        }
        // Concurrent senders must not replace another sender's queued packets.
        pending
            .entry(pending_key)
            .or_insert_with(|| ArpPendingEntry {
                entry: ArpCacheEntry::pending(target_ip),
                packet_queue: IrqSpinLock::new(Vec::new()),
            });
        drop(pending);

        // Build Ethernet frame for ARP broadcast
        let mut eth_context = LayerContext::new();
        eth_context.set("eth_dst_mac", &[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        eth_context.set("eth_src_mac", &local_mac);
        eth_context.set("interface", interface.as_bytes());
        eth_context.set(
            "eth_type",
            &crate::network::ethernet::ether_type::ARP.to_be_bytes(),
        );

        // ARP packet bytes
        let arp_bytes = arp_packet.to_bytes();

        // Send through Ethernet layer
        if !next_layers.is_empty() {
            next_layers[0].send(&arp_bytes, &eth_context, &next_layers[1..])?;

            // Update statistics
            let mut stats = self.stats.write();
            stats.packets_sent += 1;
            stats.bytes_sent += (28 + 14) as u64; // ARP (28) + Ethernet header (14)
        } else {
            // Fallback: Send directly through default interface's Ethernet layer
            if let Some(eth_layer) = self
                .network
                .get()
                .and_then(|network| network.get_layer("ethernet"))
            {
                eth_layer.send(&arp_bytes, &eth_context, &[])?;

                // Update statistics
                let mut stats = self.stats.write();
                stats.packets_sent += 1;
                stats.bytes_sent += (28 + 14) as u64; // ARP (28) + Ethernet header (14)
            }
        }

        Ok(())
    }

    /// Process received ARP packet
    ///
    /// # Arguments
    ///
    /// * `arp_bytes` - Raw ARP packet bytes
    /// * `interface` - Interface the packet was received on (optional)
    pub fn receive_packet_on_interface(
        &self,
        arp_bytes: &[u8],
        interface: Option<&str>,
    ) -> Result<(), SocketError> {
        // Parse ARP packet
        let arp_packet = ArpPacket::from_bytes(arp_bytes).ok_or(SocketError::InvalidPacket)?;

        // Get interface (from parameter or default)
        let iface = match interface
            .map(alloc::string::String::from)
            .or_else(|| self.get_default_interface())
            .or_else(|| {
                self.network
                    .get()
                    .and_then(|network| network.get_default_interface())
                    .map(|i| alloc::string::String::from(i.name()))
            }) {
            Some(name) => name,
            None => return Err(SocketError::NoRoute),
        };

        // Get local MAC/IP for this interface
        let local_mac = self.get_local_mac_for_interface(&iface);
        let local_ip = self.get_local_ip_for_interface(&iface);

        // Get sender and target IP addresses
        let sender_ip = Ipv4Address::from_bytes(arp_packet.sender_ip);
        let target_ip = Ipv4Address::from_bytes(arp_packet.target_ip);

        // Process ARP request
        if arp_packet.is_request() {
            // Cache sender information from the request (helps avoid extra ARP round-trips)
            // Publish the learned MAC and detach waiters atomically with TX admission.
            let pending_entry = self.resolve_pending(&iface, sender_ip, arp_packet.sender_mac);
            if let Some(pending_entry) = pending_entry {
                let queued_packets = {
                    let mut queue = pending_entry.packet_queue.lock();
                    core::mem::take(&mut *queue)
                };
                if let Some(eth_layer) = self
                    .network
                    .get()
                    .and_then(|network| network.get_layer("ethernet"))
                {
                    if let Some(src_mac) = local_mac {
                        for packet_bytes in queued_packets {
                            let mut eth_context = LayerContext::new();
                            eth_context.set("eth_dst_mac", &arp_packet.sender_mac);
                            eth_context.set("eth_src_mac", &src_mac);
                            eth_context.set("interface", iface.as_bytes());
                            let _ = eth_layer.send_owned(packet_bytes, &eth_context, &[]);
                        }
                    }
                }
            }

            // Check if target IP is one of our local IPs on this interface
            let is_for_us = local_ip.map(|ip| ip == target_ip).unwrap_or(false);

            if is_for_us {
                if let (Some(my_mac), Some(my_ip)) = (local_mac, local_ip) {
                    // Request is for us - send reply
                    let reply = ArpPacket::reply(
                        my_mac,
                        my_ip.0,
                        arp_packet.sender_mac,
                        arp_packet.sender_ip,
                    );

                    let sender_ip_bytes = sender_ip.0;
                    println!(
                        "[ARP] Received request from {}.{}.{}.{} on {}, replying",
                        sender_ip_bytes[0],
                        sender_ip_bytes[1],
                        sender_ip_bytes[2],
                        sender_ip_bytes[3],
                        iface
                    );

                    // Build Ethernet frame for unicast reply
                    let mut eth_context = LayerContext::new();
                    eth_context.set("eth_dst_mac", &arp_packet.sender_mac);
                    eth_context.set("eth_src_mac", &my_mac);
                    eth_context.set("interface", iface.as_bytes());
                    eth_context.set(
                        "eth_type",
                        &crate::network::ethernet::ether_type::ARP.to_be_bytes(),
                    );

                    // Get Ethernet layer from NetworkManager
                    if let Some(eth_layer) = self
                        .network
                        .get()
                        .and_then(|network| network.get_layer("ethernet"))
                    {
                        let reply_bytes = reply.to_bytes();
                        eth_layer.send(&reply_bytes, &eth_context, &[])?;
                    }
                }
            }
        }
        // Process ARP reply
        else if arp_packet.is_reply() {
            // Check if this is not from ourselves
            let is_from_us = local_ip.map(|ip| ip == sender_ip).unwrap_or(false);

            if !is_from_us {
                // Check if we have a pending request for this IP on this interface
                let pending_entry = self.resolve_pending(&iface, sender_ip, arp_packet.sender_mac);

                if let Some(pending_entry) = pending_entry {
                    let sender_ip_bytes = sender_ip.0;
                    println!(
                        "[ARP] Received reply for {}.{}.{}.{} -> {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X} on {}",
                        sender_ip_bytes[0],
                        sender_ip_bytes[1],
                        sender_ip_bytes[2],
                        sender_ip_bytes[3],
                        arp_packet.sender_mac[0],
                        arp_packet.sender_mac[1],
                        arp_packet.sender_mac[2],
                        arp_packet.sender_mac[3],
                        arp_packet.sender_mac[4],
                        arp_packet.sender_mac[5],
                        iface
                    );

                    // Send queued packets
                    let queued_packets = {
                        let mut queue = pending_entry.packet_queue.lock();
                        core::mem::take(&mut *queue)
                    };
                    let queued_count = queued_packets.len();
                    if queued_count > 0 {
                        println!(
                            "[ARP] Flushing {} queued packet(s) to {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                            queued_count,
                            arp_packet.sender_mac[0],
                            arp_packet.sender_mac[1],
                            arp_packet.sender_mac[2],
                            arp_packet.sender_mac[3],
                            arp_packet.sender_mac[4],
                            arp_packet.sender_mac[5]
                        );
                    }
                    if let Some(eth_layer) = self
                        .network
                        .get()
                        .and_then(|network| network.get_layer("ethernet"))
                    {
                        if let Some(src_mac) = local_mac {
                            for packet_bytes in queued_packets {
                                let mut eth_context = LayerContext::new();
                                eth_context.set("eth_dst_mac", &arp_packet.sender_mac);
                                eth_context.set("eth_src_mac", &src_mac);
                                eth_context.set("interface", iface.as_bytes());
                                // Set EtherType to IPv4 (queued packets are IP packets)
                                eth_context.set(
                                    "eth_type",
                                    &crate::network::ethernet::ether_type::IPV4.to_be_bytes(),
                                );

                                println!(
                                    "[ARP] Sending queued packet ({} bytes) via {}",
                                    packet_bytes.len(),
                                    iface
                                );
                                let _ = eth_layer.send_owned(packet_bytes, &eth_context, &[]);
                            }
                        }
                    }
                } else {
                    // Not in pending list, but cache the reply anyway
                    let sender_ip_bytes = sender_ip.0;
                    println!(
                        "[ARP] Received unsolicited reply for {}.{}.{}.{} on {}",
                        sender_ip_bytes[0],
                        sender_ip_bytes[1],
                        sender_ip_bytes[2],
                        sender_ip_bytes[3],
                        iface
                    );
                }

                let mut stats = self.stats.write();
                stats.packets_received += 1;
                stats.bytes_received += (arp_bytes.len() + 14) as u64;
            }
        }

        Ok(())
    }

    /// Process received ARP packet (legacy interface)
    pub fn receive_packet(&self, arp_bytes: &[u8]) -> Result<(), SocketError> {
        self.receive_packet_on_interface(arp_bytes, None)
    }

    /// Queue a packet waiting for ARP resolution on a specific interface
    pub fn queue_packet_on_interface(
        &self,
        interface: &str,
        ip_address: Ipv4Address,
        packet: Vec<u8>,
    ) {
        self.queue_owned_packet_on_interface(interface, ip_address, PacketBuffer::from_vec(packet));
    }

    /// Keep header space and payload ownership intact until neighbor resolution.
    pub fn queue_owned_packet_on_interface(
        &self,
        interface: &str,
        ip_address: Ipv4Address,
        packet: PacketBuffer,
    ) {
        let pending_key = (
            alloc::string::String::from(interface),
            u32::from_be_bytes(ip_address.0),
        );
        let mut pending = self.pending.write();
        // Serialize admission with clear_interface's pending-map lock. A packet
        // racing retirement cannot recreate an old-generation pending queue.
        if let Some(token) = packet.link_token() {
            if self
                .network
                .get()
                .and_then(|network| network.get_interface(interface))
                .and_then(|i| i.packet_token().ok())
                .flatten()
                != Some(token)
            {
                return;
            }
        }

        // The reply may have arrived after resolve_dst_mac's initial miss.
        // Resolution publishes under this same pending lock, so either this
        // packet joins its waiter list or sees the learned MAC and sends now.
        if let Some(mac) = self.lookup_on_interface(interface, ip_address) {
            drop(pending);
            if let (Some(eth), Some(src)) = (
                self.network
                    .get()
                    .and_then(|network| network.get_layer("ethernet")),
                self.get_local_mac_for_interface(interface),
            ) {
                let mut context = LayerContext::new();
                context.set("eth_dst_mac", &mac);
                context.set("eth_src_mac", &src);
                context.set("interface", interface.as_bytes());
                context.set(
                    "eth_type",
                    &crate::network::ethernet::ether_type::IPV4.to_be_bytes(),
                );
                // send_owned retains the original incarnation token; a link
                // retired after the lookup still rejects the old packet.
                let _ = eth.send_owned(packet, &context, &[]);
            }
            return;
        }

        if let Some(entry) = pending.get_mut(&pending_key) {
            entry.packet_queue.lock().push(packet);
        } else {
            // Pending entry doesn't exist yet - create one with this packet
            // This can happen due to timing issues
            let ip_bytes = ip_address.0;
            println!(
                "[ARP] Creating pending entry for {}.{}.{}.{} to queue packet",
                ip_bytes[0], ip_bytes[1], ip_bytes[2], ip_bytes[3]
            );
            let mut queue = Vec::new();
            queue.push(packet);
            pending.insert(
                pending_key,
                ArpPendingEntry {
                    entry: ArpCacheEntry::pending(ip_address),
                    packet_queue: IrqSpinLock::new(queue),
                },
            );
        }

        drop(pending);
    }

    /// Queue a packet waiting for ARP resolution (uses default interface)
    pub fn queue_packet(&self, ip_address: Ipv4Address, packet: Vec<u8>) {
        if let Some(interface) = self.get_default_interface() {
            self.queue_packet_on_interface(&interface, ip_address, packet);
        }
    }

    /// Get current timestamp (placeholder - should use actual system time)
    fn get_timestamp(&self) -> u64 {
        self.packet_counter.fetch_add(1, Ordering::SeqCst) as u64
    }

    /// Check if IP address is resolved on default interface
    pub fn is_resolved(&self, ip_address: Ipv4Address) -> bool {
        self.lookup(ip_address).is_some()
    }

    /// Check if IP address is resolved on a specific interface
    pub fn is_resolved_on_interface(&self, interface: &str, ip_address: Ipv4Address) -> bool {
        self.lookup_on_interface(interface, ip_address).is_some()
    }
}

impl NetworkLayer for ArpLayer {
    fn register_protocol(&self, _proto_num: u16, _handler: Arc<dyn NetworkLayer>) {
        // ARP doesn't register upper protocols
    }

    fn send(
        &self,
        _packet: &[u8],
        _context: &LayerContext,
        _next_layers: &[Arc<dyn NetworkLayer>],
    ) -> Result<(), SocketError> {
        // ARP send is handled through specific methods
        Ok(())
    }

    fn receive(&self, packet: &[u8], _context: Option<&LayerContext>) -> Result<(), SocketError> {
        {
            let mut stats = self.stats.write();
            stats.packets_received += 1;
            stats.bytes_received += packet.len() as u64;
        }

        self.receive_packet(packet)
    }

    fn name(&self) -> &'static str {
        "ARP"
    }

    fn stats(&self) -> NetworkLayerStats {
        self.stats.read().clone()
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn test_arp_packet_request() {
        let sender_ip = [192, 168, 1, 100];
        let target_ip = [192, 168, 1, 1];

        let packet = ArpPacket::request(sender_ip, target_ip);

        assert!(packet.is_request());
        assert!(!packet.is_reply());
        assert_eq!(packet.sender_ip, sender_ip);
        assert_eq!(packet.target_ip, target_ip);
        let operation_value = unsafe { core::ptr::addr_of!(packet.operation).read_unaligned() };
        assert_eq!(operation_value, operation::REQUEST);
    }

    #[test_case]
    fn test_arp_packet_reply() {
        let sender_mac = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
        let sender_ip = [192, 168, 1, 1];
        let target_mac = [0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb];
        let target_ip = [192, 168, 1, 100];

        let packet = ArpPacket::reply(sender_mac, sender_ip, target_mac, target_ip);

        assert!(!packet.is_request());
        assert!(packet.is_reply());
        assert_eq!(packet.sender_mac, sender_mac);
        assert_eq!(packet.sender_ip, sender_ip);
        assert_eq!(packet.target_mac, target_mac);
        assert_eq!(packet.target_ip, target_ip);
        let operation_value = unsafe { core::ptr::addr_of!(packet.operation).read_unaligned() };
        assert_eq!(operation_value, operation::REPLY);
    }

    #[test_case]
    fn test_arp_packet_serialization() {
        let sender_mac = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
        let sender_ip = [192, 168, 1, 1];
        let target_mac = [0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb];
        let target_ip = [192, 168, 1, 2];

        let packet = ArpPacket::reply(sender_mac, sender_ip, target_mac, target_ip);
        let bytes = packet.to_bytes();

        assert_eq!(bytes.len(), 28);
        assert_eq!(&bytes[0..2], HTYPE_ETHERNET.to_be_bytes()); // htype
        assert_eq!(&bytes[2..4], PTYPE_IPV4.to_be_bytes()); // ptype
        assert_eq!(bytes[4], HLEN_ETHERNET); // hlen
        assert_eq!(bytes[5], PLEN_IPV4); // plen
        assert_eq!(&bytes[6..8], operation::REPLY.to_be_bytes()); // operation
        assert_eq!(&bytes[8..14], &sender_mac); // sender_mac
        assert_eq!(&bytes[14..18], &sender_ip); // sender_ip
        assert_eq!(&bytes[18..24], &target_mac); // target_mac
        assert_eq!(&bytes[24..28], &target_ip); // target_ip
    }

    #[test_case]
    fn test_arp_packet_parsing() {
        let sender_mac = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
        let sender_ip = [192, 168, 1, 1];
        let target_mac = [0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb];
        let target_ip = [192, 168, 1, 100];

        let original = ArpPacket::reply(sender_mac, sender_ip, target_mac, target_ip);
        let bytes = original.to_bytes();

        let parsed = ArpPacket::from_bytes(&bytes).unwrap();

        let parsed_htype = unsafe { core::ptr::addr_of!(parsed.htype).read_unaligned() };
        let original_htype = unsafe { core::ptr::addr_of!(original.htype).read_unaligned() };
        assert_eq!(parsed_htype, original_htype);
        let parsed_ptype = unsafe { core::ptr::addr_of!(parsed.ptype).read_unaligned() };
        let original_ptype = unsafe { core::ptr::addr_of!(original.ptype).read_unaligned() };
        assert_eq!(parsed_ptype, original_ptype);
        assert_eq!(parsed.hlen, original.hlen);
        assert_eq!(parsed.plen, original.plen);
        let parsed_operation = unsafe { core::ptr::addr_of!(parsed.operation).read_unaligned() };
        let original_operation =
            unsafe { core::ptr::addr_of!(original.operation).read_unaligned() };
        assert_eq!(parsed_operation, original_operation);
        assert_eq!(parsed.sender_mac, original.sender_mac);
        assert_eq!(parsed.sender_ip, original.sender_ip);
        assert_eq!(parsed.target_mac, original.target_mac);
        assert_eq!(parsed.target_ip, original.target_ip);
    }

    #[test_case]
    fn test_arp_cache_entry() {
        let ip = Ipv4Address::new(192, 168, 1, 1);
        let mac = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];

        let entry = ArpCacheEntry::new(ip, mac);

        assert_eq!(entry.ip_address, ip);
        assert_eq!(entry.mac_address, mac);
        assert_eq!(entry.state, ArpEntryState::Valid);
    }

    #[test_case]
    fn test_arp_constants() {
        assert_eq!(HTYPE_ETHERNET, 0x0001);
        assert_eq!(PTYPE_IPV4, 0x0800);
        assert_eq!(HLEN_ETHERNET, 6);
        assert_eq!(PLEN_IPV4, 4);
    }
    #[test_case]
    fn arp_pending_packet_retains_headroom_and_payload_ownership() {
        let arp = ArpLayer::new();
        let ip = Ipv4Address::new(192, 168, 1, 1);
        let original = alloc::vec![0xa5; 40];
        let packet = PacketBuffer::from_slice(&original, 14).unwrap();
        let address = packet.as_slice().as_ptr();
        arp.queue_owned_packet_on_interface("owned-test", ip, packet);
        drop(original);
        let pending = arp
            .pending
            .write()
            .remove(&("owned-test".into(), u32::from_be_bytes(ip.0)))
            .unwrap();
        let mut packet = pending.packet_queue.lock().pop().unwrap();
        packet.prepend(&[0xee; 14]).unwrap();
        packet.pad_to(60).unwrap();
        let frame = packet.into_vec();
        assert_eq!(frame[14..].as_ptr(), address);
        assert_eq!(&frame[14..54], &[0xa5; 40]);
        assert_eq!(&frame[54..], &[0; 6]);
    }
}
