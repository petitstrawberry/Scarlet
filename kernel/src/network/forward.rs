//! IPv4 forwarding and source NAT for one network domain.
//!
//! A domain with forwarding enabled routes IPv4 packets that are not
//! addressed to it out of the interface its routing table selects, after
//! decrementing their TTL. Masquerade rules rewrite the source of packets
//! from a private prefix to the primary address of the outgoing interface,
//! so a container behind a veth pair can reach networks that only know the
//! host. Replies to a masqueraded flow are translated back and forwarded to
//! the original sender before local delivery is considered.
//!
//! TCP and UDP flows are tracked by port, ICMP echo by identifier. Other
//! protocols and fragmented packets are forwarded only when no translation
//! is needed. Forwarding is off in every domain until it is enabled, as on
//! Linux.

use alloc::{collections::BTreeMap, string::String, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use crate::network::NetworkManager;
use crate::network::ipv4::{Ipv4Address, Ipv4Layer, protocol};
use crate::network::protocol_stack::LayerContext;
use crate::sync::{IrqRwSpinLock, IrqSpinLock};

/// Masqueraded flows use ports outside the local ephemeral range (49152+).
const NAT_PORT_FIRST: u16 = 32768;
const NAT_PORT_LAST: u16 = 49151;
const MAX_FLOWS: usize = 4096;
const SWEEP_INTERVAL_NS: u64 = 10_000_000_000;
const TCP_TIMEOUT_NS: u64 = 3_600_000_000_000;
const UDP_TIMEOUT_NS: u64 = 180_000_000_000;
const ICMP_TIMEOUT_NS: u64 = 30_000_000_000;

const ICMP_ECHO_REPLY: u8 = 0;
const ICMP_ECHO_REQUEST: u8 = 8;

/// Translate packets from `source/prefix_len` leaving `interface` to that
/// interface's primary address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MasqueradeRule {
    pub source: Ipv4Address,
    pub prefix_len: u8,
    pub interface: String,
}

impl MasqueradeRule {
    fn matches(&self, source: [u8; 4], interface: &str) -> bool {
        self.interface == interface && prefix_contains(self.source.0, self.prefix_len, source)
    }
}

fn prefix_contains(network: [u8; 4], prefix_len: u8, address: [u8; 4]) -> bool {
    if prefix_len == 0 {
        return true;
    }
    let mask = u32::MAX << (32 - u32::from(prefix_len.min(32)));
    u32::from_be_bytes(network) & mask == u32::from_be_bytes(address) & mask
}

/// `(protocol, inner address, inner port, remote address, remote port)`.
type OutboundKey = (u8, [u8; 4], u16, [u8; 4], u16);
/// `(protocol, translated address, translated port, remote address, remote port)`.
type InboundKey = (u8, [u8; 4], u16, [u8; 4], u16);

struct Flow {
    outbound: OutboundKey,
    last_used_ns: u64,
}

#[derive(Default)]
struct FlowTable {
    outbound: BTreeMap<OutboundKey, InboundKey>,
    inbound: BTreeMap<InboundKey, Flow>,
    next_port: u16,
    last_sweep_ns: u64,
}

fn timeout_ns(protocol: u8) -> u64 {
    match protocol {
        protocol::TCP => TCP_TIMEOUT_NS,
        protocol::UDP => UDP_TIMEOUT_NS,
        _ => ICMP_TIMEOUT_NS,
    }
}

impl FlowTable {
    fn sweep(&mut self, now: u64) {
        if now.saturating_sub(self.last_sweep_ns) < SWEEP_INTERVAL_NS
            && self.inbound.len() < MAX_FLOWS
        {
            return;
        }
        self.last_sweep_ns = now;
        let expired: Vec<InboundKey> = self
            .inbound
            .iter()
            .filter(|(key, flow)| now.saturating_sub(flow.last_used_ns) > timeout_ns(key.0))
            .map(|(key, _)| *key)
            .collect();
        for key in expired {
            if let Some(flow) = self.inbound.remove(&key) {
                self.outbound.remove(&flow.outbound);
            }
        }
    }

    /// The translated endpoint for an outbound flow, allocated on first use.
    fn translate_outbound(&mut self, key: OutboundKey, address: [u8; 4], now: u64) -> Option<u16> {
        if let Some(inbound) = self.outbound.get(&key).copied() {
            if inbound.1 == address
                && let Some(flow) = self.inbound.get_mut(&inbound)
            {
                flow.last_used_ns = now;
                return Some(inbound.2);
            }
            // The interface address changed: start a new mapping.
            self.outbound.remove(&key);
            self.inbound.remove(&inbound);
        }
        self.sweep(now);
        if self.inbound.len() >= MAX_FLOWS {
            return None;
        }
        let (protocol, _, _, remote, remote_port) = key;
        let span = u32::from(NAT_PORT_LAST - NAT_PORT_FIRST) + 1;
        if self.next_port < NAT_PORT_FIRST {
            self.next_port = NAT_PORT_FIRST;
        }
        for _ in 0..span {
            let port = self.next_port;
            self.next_port = if port == NAT_PORT_LAST {
                NAT_PORT_FIRST
            } else {
                port + 1
            };
            let inbound = (protocol, address, port, remote, remote_port);
            if !self.inbound.contains_key(&inbound) {
                self.inbound.insert(
                    inbound,
                    Flow {
                        outbound: key,
                        last_used_ns: now,
                    },
                );
                self.outbound.insert(key, inbound);
                return Some(port);
            }
        }
        None
    }

    fn translate_inbound(&mut self, key: InboundKey, now: u64) -> Option<([u8; 4], u16)> {
        let flow = self.inbound.get_mut(&key)?;
        if now.saturating_sub(flow.last_used_ns) > timeout_ns(key.0) {
            let outbound = flow.outbound;
            self.inbound.remove(&key);
            self.outbound.remove(&outbound);
            return None;
        }
        flow.last_used_ns = now;
        Some((flow.outbound.1, flow.outbound.2))
    }
}

/// Forwarding state of one network domain.
pub struct Ipv4Forwarding {
    enabled: AtomicBool,
    masquerade: IrqRwSpinLock<Vec<MasqueradeRule>>,
    flows: IrqSpinLock<FlowTable>,
}

impl Default for Ipv4Forwarding {
    fn default() -> Self {
        Self::new()
    }
}

impl Ipv4Forwarding {
    pub fn new() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            masquerade: IrqRwSpinLock::new(Vec::new()),
            flows: IrqSpinLock::new(FlowTable::default()),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    /// Add a masquerade rule. An identical rule is not added twice.
    pub fn add_masquerade(&self, rule: MasqueradeRule) -> Result<(), &'static str> {
        if rule.prefix_len > 32 || rule.interface.is_empty() || rule.interface.len() >= 32 {
            return Err("Invalid masquerade rule");
        }
        let mut rules = self.masquerade.write();
        if !rules.contains(&rule) {
            rules.push(rule);
        }
        Ok(())
    }

    pub fn remove_masquerade(&self, rule: &MasqueradeRule) -> Result<(), &'static str> {
        let mut rules = self.masquerade.write();
        let before = rules.len();
        rules.retain(|existing| existing != rule);
        if rules.len() == before {
            return Err("Masquerade rule not found");
        }
        Ok(())
    }

    fn masquerades(&self, source: [u8; 4], interface: &str) -> bool {
        self.masquerade
            .read()
            .iter()
            .any(|rule| rule.matches(source, interface))
    }
}

/// Byte offsets of an IPv4 packet that NAT reads or rewrites.
struct Parsed {
    header_len: usize,
    total_len: usize,
    protocol: u8,
    source: [u8; 4],
    destination: [u8; 4],
    fragmented: bool,
}

fn parse(packet: &[u8]) -> Option<Parsed> {
    if packet.len() < 20 || packet[0] >> 4 != 4 {
        return None;
    }
    let header_len = usize::from(packet[0] & 0x0f) * 4;
    let total_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    if header_len < 20 || total_len < header_len || total_len > packet.len() {
        return None;
    }
    let flags_fragment = u16::from_be_bytes([packet[6], packet[7]]);
    Some(Parsed {
        header_len,
        total_len,
        protocol: packet[9],
        source: [packet[12], packet[13], packet[14], packet[15]],
        destination: [packet[16], packet[17], packet[18], packet[19]],
        // More fragments set, or a non-zero offset.
        fragmented: flags_fragment & 0x3fff != 0,
    })
}

/// The port-like identifiers NAT translates: TCP/UDP ports, or the ICMP
/// echo identifier as both. Offsets are relative to the transport header.
struct Endpoints {
    source: u16,
    destination: u16,
    source_offset: usize,
    destination_offset: usize,
    checksum_offset: usize,
    /// The checksum covers the IPv4 pseudo-header.
    pseudo_header: bool,
}

fn endpoints(parsed: &Parsed, packet: &[u8]) -> Option<Endpoints> {
    if parsed.fragmented {
        return None;
    }
    let transport = &packet[parsed.header_len..parsed.total_len];
    let read = |offset: usize| u16::from_be_bytes([transport[offset], transport[offset + 1]]);
    match parsed.protocol {
        protocol::TCP if transport.len() >= 20 => Some(Endpoints {
            source: read(0),
            destination: read(2),
            source_offset: 0,
            destination_offset: 2,
            checksum_offset: 16,
            pseudo_header: true,
        }),
        protocol::UDP if transport.len() >= 8 => Some(Endpoints {
            source: read(0),
            destination: read(2),
            source_offset: 0,
            destination_offset: 2,
            checksum_offset: 6,
            pseudo_header: true,
        }),
        protocol::ICMP
            if transport.len() >= 8
                && matches!(transport[0], ICMP_ECHO_REQUEST | ICMP_ECHO_REPLY) =>
        {
            // The identifier names the flow in both directions.
            Some(Endpoints {
                source: read(4),
                destination: 0,
                source_offset: 4,
                destination_offset: 4,
                checksum_offset: 2,
                pseudo_header: false,
            })
        }
        _ => None,
    }
}

/// Fold `old` out of and `new` into a ones'-complement checksum (RFC 1624).
fn adjust_checksum(checksum: u16, old: &[u8], new: &[u8]) -> u16 {
    let mut sum = u32::from(!checksum);
    for word in old.chunks(2) {
        sum += u32::from(!u16::from_be_bytes([word[0], *word.get(1).unwrap_or(&0)]));
    }
    for word in new.chunks(2) {
        sum += u32::from(u16::from_be_bytes([word[0], *word.get(1).unwrap_or(&0)]));
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Rewrite one address (`address_offset` 12 for source, 16 for destination)
/// and one transport identifier, keeping the transport checksum valid.
fn rewrite(
    packet: &mut [u8],
    parsed: &Parsed,
    ends: &Endpoints,
    address_offset: usize,
    address: [u8; 4],
    port_offset: usize,
    port: u16,
) {
    let old_address: [u8; 4] = packet[address_offset..address_offset + 4]
        .try_into()
        .unwrap();
    packet[address_offset..address_offset + 4].copy_from_slice(&address);

    let transport = &mut packet[parsed.header_len..parsed.total_len];
    let old_port = [transport[port_offset], transport[port_offset + 1]];
    let new_port = port.to_be_bytes();
    transport[port_offset..port_offset + 2].copy_from_slice(&new_port);

    let checksum_at = ends.checksum_offset;
    let checksum = u16::from_be_bytes([transport[checksum_at], transport[checksum_at + 1]]);
    // A zero UDP checksum means none was sent.
    if parsed.protocol == protocol::UDP && checksum == 0 {
        return;
    }
    let mut checksum = adjust_checksum(checksum, &old_port, &new_port);
    if ends.pseudo_header {
        checksum = adjust_checksum(checksum, &old_address, &address);
    }
    if parsed.protocol == protocol::UDP && checksum == 0 {
        checksum = 0xffff;
    }
    transport[checksum_at..checksum_at + 2].copy_from_slice(&checksum.to_be_bytes());
}

fn monotonic_ns() -> u64 {
    crate::timer::get_time_ns()
}

/// Handle an IPv4 packet received on `interface` that may not be for this
/// domain.
///
/// # Returns
///
/// `true` if the packet was translated, forwarded or dropped here, `false`
/// if it is left to local delivery.
pub(crate) fn route_ingress(network: &NetworkManager, ip: &Ipv4Layer, packet: &[u8]) -> bool {
    let Some(parsed) = parse(packet) else {
        return false;
    };
    let forwarding = network.ipv4_forwarding();

    // A reply to a masqueraded flow goes back to the original sender.
    if let Some(ends) = endpoints(&parsed, packet) {
        let remote_port = if parsed.protocol == protocol::ICMP {
            0
        } else {
            ends.source
        };
        let nat_port = if parsed.protocol == protocol::ICMP {
            ends.source
        } else {
            ends.destination
        };
        let key = (
            parsed.protocol,
            parsed.destination,
            nat_port,
            parsed.source,
            remote_port,
        );
        let original = forwarding
            .flows
            .lock()
            .translate_inbound(key, monotonic_ns());
        if let Some((address, port)) = original {
            let mut packet = packet[..parsed.total_len].to_vec();
            rewrite(
                &mut packet,
                &parsed,
                &ends,
                16,
                address,
                ends.destination_offset,
                port,
            );
            forward(network, ip, packet, false);
            return true;
        }
    }

    if !forwarding.is_enabled() {
        return false;
    }
    let destination = Ipv4Address::from_bytes(parsed.destination);
    if destination.is_broadcast()
        || destination.is_loopback()
        || parsed.destination[0] >= 224
        || ip.is_local_or_broadcast(destination)
    {
        return false;
    }
    if parsed.source[0] == 127 {
        return true;
    }
    forward(network, ip, packet[..parsed.total_len].to_vec(), true);
    true
}

/// Route `packet` out of this domain, translating its source when a
/// masquerade rule asks for it. Undeliverable packets are dropped.
fn forward(network: &NetworkManager, ip: &Ipv4Layer, mut packet: Vec<u8>, translate: bool) {
    let Some(parsed) = parse(&packet) else {
        return;
    };
    if packet[8] <= 1 {
        return;
    }
    packet[8] -= 1;

    let destination = Ipv4Address::from_bytes(parsed.destination);
    let Some((interface, _, gateway)) = ip.select_source(destination) else {
        return;
    };

    if translate
        && network
            .ipv4_forwarding()
            .masquerades(parsed.source, &interface)
    {
        let Some(address) = ip.get_primary_ip(&interface) else {
            return;
        };
        let Some(ends) = endpoints(&parsed, &packet) else {
            // Only flows NAT can tell apart are translated.
            return;
        };
        let remote_port = if parsed.protocol == protocol::ICMP {
            0
        } else {
            ends.destination
        };
        let key = (
            parsed.protocol,
            parsed.source,
            ends.source,
            parsed.destination,
            remote_port,
        );
        let port = network.ipv4_forwarding().flows.lock().translate_outbound(
            key,
            address.0,
            monotonic_ns(),
        );
        let Some(port) = port else {
            return;
        };
        rewrite(
            &mut packet,
            &parsed,
            &ends,
            12,
            address.0,
            ends.source_offset,
            port,
        );
    }

    packet[10] = 0;
    packet[11] = 0;
    let checksum = crate::network::ipv4::checksum_from_bytes(&packet[..parsed.header_len]);
    packet[10..12].copy_from_slice(&checksum.to_be_bytes());

    if !ip.admit_traffic(
        &interface,
        crate::network::traffic::Direction::Transmit,
        packet.len(),
    ) {
        return;
    }
    let Some(ethernet) = network.get_layer("ethernet") else {
        return;
    };
    let mut context = LayerContext::new();
    context.set(
        "eth_type",
        &crate::network::ethernet::ether_type::IPV4.to_be_bytes(),
    );
    context.set("interface", interface.as_bytes());
    context.set("next_hop", &gateway.unwrap_or(destination).0);
    let _ = ethernet.send(&packet, &context, &[]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::socket::{Inet4SocketAddress, SocketAddress, SocketControl, SocketObject};
    use crate::network::udp::{UdpLayer, UdpSocket};
    use crate::object::capability::Selectable;
    use alloc::sync::Arc;

    fn udp_socket(network: &NetworkManager, address: [u8; 4], port: u16) -> Arc<UdpSocket> {
        let layer = network.get_layer("udp").unwrap();
        let socket = layer
            .as_any()
            .downcast_ref::<UdpLayer>()
            .unwrap()
            .create_socket();
        SocketControl::bind(
            socket.as_ref(),
            &SocketAddress::Inet(Inet4SocketAddress::new(address, port)),
        )
        .unwrap();
        socket.set_nonblocking(true);
        socket
    }

    fn drain_ingress() {
        while crate::network::receive::drain_queued_rx_packets(64) > 0 {}
    }

    fn configure(network: &NetworkManager, name: &str, address: [u8; 4], gateway: Option<[u8; 4]>) {
        crate::network::config::configure_interface_ipv4(
            network,
            name,
            Ipv4Address::from_bytes(address),
            Ipv4Address::new(255, 255, 255, 0),
            gateway.map(Ipv4Address::from_bytes),
            100,
            true,
        )
        .unwrap();
    }

    /// A router domain between a client network 10.201.0.0/24 and an
    /// upstream network 192.168.51.0/24. The upstream host routes back
    /// through the router only when `upstream_routes_back` is set.
    struct Topology {
        router: Arc<NetworkManager>,
        client: Arc<NetworkManager>,
        upstream: Arc<NetworkManager>,
        _links: [Arc<crate::network::veth::VethInterface>; 4],
    }

    fn topology(tag: &str, upstream_routes_back: bool) -> Topology {
        let router = NetworkManager::new_domain();
        let client = NetworkManager::new_domain();
        let upstream = NetworkManager::new_domain();
        let inside = alloc::format!("fwin{tag}");
        let outside = alloc::format!("fwout{tag}");
        let (a, b) = crate::network::veth::create_pair(&router, &inside, &client, "eth0").unwrap();
        let (c, d) =
            crate::network::veth::create_pair(&router, &outside, &upstream, "eth0").unwrap();
        configure(&router, &inside, [10, 201, 0, 1], None);
        configure(&router, &outside, [192, 168, 51, 1], None);
        configure(&client, "eth0", [10, 201, 0, 2], Some([10, 201, 0, 1]));
        configure(
            &upstream,
            "eth0",
            [192, 168, 51, 2],
            upstream_routes_back.then_some([192, 168, 51, 1]),
        );
        Topology {
            router,
            client,
            upstream,
            _links: [a, b, c, d],
        }
    }

    fn source_of(socket: &UdpSocket, expected: &[u8]) -> Option<SocketAddress> {
        let mut buffer = [0u8; 32];
        let (count, source) = socket.recvfrom(&mut buffer, 0).ok()?;
        assert_eq!(&buffer[..count], expected);
        Some(source)
    }

    fn inet(address: &SocketAddress) -> ([u8; 4], u16) {
        let SocketAddress::Inet(address) = address else {
            panic!("UDP address must be IPv4");
        };
        (address.addr, address.port)
    }

    #[test_case]
    fn a_domain_does_not_forward_until_enabled() {
        let net = topology("0", true);
        let server = udp_socket(&net.upstream, [192, 168, 51, 2], 5400);
        let client = udp_socket(&net.client, [10, 201, 0, 2], 4100);
        let destination = SocketAddress::Inet(Inet4SocketAddress::new([192, 168, 51, 2], 5400));

        assert_eq!(client.sendto(b"blocked", &destination, 0), Ok(7));
        drain_ingress();
        assert!(source_of(&server, b"blocked").is_none());

        net.router.ipv4_forwarding().set_enabled(true);
        assert_eq!(client.sendto(b"routed", &destination, 0), Ok(6));
        drain_ingress();
        let source = source_of(&server, b"routed").unwrap();
        // Plain forwarding keeps the client's own address.
        assert_eq!(inet(&source), ([10, 201, 0, 2], 4100));
        assert_eq!(server.sendto(b"reply", &source, 0), Ok(5));
        drain_ingress();
        assert!(source_of(&client, b"reply").is_some());
    }

    #[test_case]
    fn masquerade_hides_the_client_behind_the_router() {
        let net = topology("1", false);
        let forwarding = net.router.ipv4_forwarding();
        forwarding.set_enabled(true);
        forwarding
            .add_masquerade(MasqueradeRule {
                source: Ipv4Address::new(10, 201, 0, 0),
                prefix_len: 24,
                interface: String::from("fwout1"),
            })
            .unwrap();

        let server = udp_socket(&net.upstream, [192, 168, 51, 2], 5401);
        let client = udp_socket(&net.client, [10, 201, 0, 2], 4101);
        let destination = SocketAddress::Inet(Inet4SocketAddress::new([192, 168, 51, 2], 5401));
        assert_eq!(client.sendto(b"out", &destination, 0), Ok(3));
        drain_ingress();

        // Upstream has no route to the client network, only to the router.
        let source = source_of(&server, b"out").unwrap();
        let (address, port) = inet(&source);
        assert_eq!(address, [192, 168, 51, 1]);
        assert!((NAT_PORT_FIRST..=NAT_PORT_LAST).contains(&port));

        assert_eq!(server.sendto(b"in", &source, 0), Ok(2));
        drain_ingress();
        let reply = source_of(&client, b"in").unwrap();
        assert_eq!(inet(&reply), ([192, 168, 51, 2], 5401));

        // A second datagram of the flow reuses its mapping. (UDP recvfrom
        // reports the socket's first peer, so the table is checked instead.)
        assert_eq!(client.sendto(b"out", &destination, 0), Ok(3));
        drain_ingress();
        assert!(source_of(&server, b"out").is_some());
        {
            let flows = forwarding.flows.lock();
            assert_eq!(flows.outbound.len(), 1);
            assert_eq!(flows.inbound.keys().next().unwrap().2, port);
        }

        // Without the rule, the router no longer translates new flows.
        forwarding
            .remove_masquerade(&MasqueradeRule {
                source: Ipv4Address::new(10, 201, 0, 0),
                prefix_len: 24,
                interface: String::from("fwout1"),
            })
            .unwrap();
        let server = udp_socket(&net.upstream, [192, 168, 51, 2], 5402);
        let destination = SocketAddress::Inet(Inet4SocketAddress::new([192, 168, 51, 2], 5402));
        let other = udp_socket(&net.client, [10, 201, 0, 2], 4102);
        assert_eq!(other.sendto(b"raw", &destination, 0), Ok(3));
        drain_ingress();
        let source = source_of(&server, b"raw").unwrap();
        assert_eq!(inet(&source), ([10, 201, 0, 2], 4102));
    }

    #[test_case]
    fn prefixes_match_only_their_network() {
        assert!(prefix_contains([10, 200, 0, 0], 24, [10, 200, 0, 9]));
        assert!(!prefix_contains([10, 200, 0, 0], 24, [10, 200, 1, 9]));
        assert!(prefix_contains([0, 0, 0, 0], 0, [8, 8, 8, 8]));
        assert!(prefix_contains([10, 200, 0, 7], 32, [10, 200, 0, 7]));
    }

    #[test_case]
    fn incremental_checksum_matches_a_full_recomputation() {
        let header = [
            0x45u8, 0, 0, 0x54, 0, 0, 0x40, 0, 0x40, 0x01, 0, 0, 10, 200, 0, 2, 8, 8, 8, 8,
        ];
        let original = crate::network::ipv4::checksum_from_bytes(&header);
        let mut changed = header;
        changed[12..16].copy_from_slice(&[192, 168, 1, 5]);
        let adjusted = adjust_checksum(original, &header[12..16], &changed[12..16]);
        assert_eq!(
            adjusted,
            crate::network::ipv4::checksum_from_bytes(&changed)
        );
    }

    #[test_case]
    fn flows_get_distinct_ports_and_translate_back() {
        let mut table = FlowTable::default();
        let nat = [192, 168, 1, 5];
        let first = (protocol::UDP, [10, 200, 0, 2], 4000, [8, 8, 8, 8], 53);
        let second = (protocol::UDP, [10, 200, 0, 3], 4000, [8, 8, 8, 8], 53);
        let first_port = table.translate_outbound(first, nat, 1).unwrap();
        let second_port = table.translate_outbound(second, nat, 2).unwrap();
        assert_ne!(first_port, second_port);
        assert_eq!(table.translate_outbound(first, nat, 3), Some(first_port));
        assert_eq!(
            table.translate_inbound((protocol::UDP, nat, first_port, [8, 8, 8, 8], 53), 4),
            Some(([10, 200, 0, 2], 4000))
        );
        // Another remote endpoint is not part of the flow.
        assert_eq!(
            table.translate_inbound((protocol::UDP, nat, first_port, [1, 1, 1, 1], 53), 5),
            None
        );
        // An idle flow expires.
        let later = 5 + UDP_TIMEOUT_NS + 1;
        assert_eq!(
            table.translate_inbound((protocol::UDP, nat, first_port, [8, 8, 8, 8], 53), later),
            None
        );
    }
}
