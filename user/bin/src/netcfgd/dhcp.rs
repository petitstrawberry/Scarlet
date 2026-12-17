//! Minimal DHCPv4 client used by `netcfgd`.
//!
//! The messages and the lease they describe come from `scarlet-dhcp`, which
//! the kernel's unikernel client shares; this module sends and waits.

use core::time::Duration;

use scarlet_os::time::monotonic_time_ns;
use std::{
    format,
    network::Ipv4Address,
    socket::{
        DatagramOps, Inet4SocketAddress, Socket, SocketAddress, SocketDomain, SocketError,
        SocketProtocol, SocketType,
    },
    string::{String, ToString},
    thread,
    vec::Vec,
};

use scarlet_dhcp::{CLIENT_PORT, MAX_MESSAGE_LEN, MessageType, Reply, SERVER_PORT};

const POLL_INTERVAL_MS: u64 = 10;
const DHCP_REJECTED_MESSAGE: &str = "DHCP server rejected the requested lease";

/// DHCP-acquired IPv4 and resolver configuration.
#[derive(Clone, Debug)]
pub struct DhcpLease {
    /// Leased client IPv4 address.
    pub address: Ipv4Address,
    /// DHCP-provided subnet mask.
    pub netmask: Ipv4Address,
    /// First DHCP-provided router, if any.
    pub gateway: Option<Ipv4Address>,
    /// DHCP-provided DNS servers in server preference order.
    pub dns_servers: Vec<Ipv4Address>,
    /// DHCP-provided local domain name.
    pub domain_name: Option<String>,
    /// DHCP server identifier used for the lease.
    pub server_identifier: Ipv4Address,
    /// Lease lifetime in seconds.
    pub lease_time_secs: u32,
    /// Suggested renewal time in seconds.
    pub renewal_time_secs: u32,
    /// Suggested rebinding time in seconds.
    pub rebinding_time_secs: u32,
}

/// Failure returned while refreshing an existing DHCP lease.
#[derive(Debug)]
pub struct RenewalError {
    message: String,
    rejected: bool,
}

impl RenewalError {
    fn other(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            rejected: false,
        }
    }

    /// Report whether the DHCP server explicitly rejected the current lease.
    ///
    /// # Returns
    ///
    /// `true` for DHCPNAK and `false` for timeouts or local socket failures.
    pub fn is_rejected(&self) -> bool {
        self.rejected
    }
}

impl core::fmt::Display for RenewalError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl From<scarlet_dhcp::Lease> for DhcpLease {
    fn from(lease: scarlet_dhcp::Lease) -> Self {
        Self {
            address: Ipv4Address(lease.address),
            netmask: Ipv4Address(lease.netmask),
            gateway: lease.gateway.map(Ipv4Address),
            dns_servers: lease.dns_servers.into_iter().map(Ipv4Address).collect(),
            domain_name: lease.domain_name,
            server_identifier: Ipv4Address(lease.server_identifier),
            lease_time_secs: lease.lease_time_secs,
            renewal_time_secs: lease.renewal_time_secs,
            rebinding_time_secs: lease.rebinding_time_secs,
        }
    }
}

impl DhcpLease {
    fn to_shared(&self) -> scarlet_dhcp::Lease {
        scarlet_dhcp::Lease {
            address: self.address.0,
            netmask: self.netmask.0,
            gateway: self.gateway.map(|gateway| gateway.0),
            dns_servers: self.dns_servers.iter().map(|server| server.0).collect(),
            domain_name: self.domain_name.clone(),
            server_identifier: self.server_identifier.0,
            lease_time_secs: self.lease_time_secs,
            renewal_time_secs: self.renewal_time_secs,
            rebinding_time_secs: self.rebinding_time_secs,
        }
    }
}

/// Acquire a DHCPv4 lease for one interface.
///
/// The socket is explicitly bound to the requested interface so acquisition
/// works before the interface has an IPv4 address and does not depend on the
/// process-global default interface.
///
/// # Arguments
///
/// * `interface` - Registered interface name.
/// * `mac_address` - Interface MAC address used as the DHCP client identity.
/// * `timeout_ms` - Time to wait for each offer or acknowledgement.
/// * `attempts` - Maximum discovery attempts.
///
/// # Returns
///
/// A validated DHCP lease, or a diagnostic error after all attempts fail.
pub fn acquire(
    interface: &str,
    mac_address: [u8; 6],
    timeout_ms: u64,
    attempts: u32,
) -> Result<DhcpLease, String> {
    let socket = Socket::new_with_domain(
        SocketDomain::Inet4,
        SocketType::Datagram,
        SocketProtocol::Udp,
    )
    .map_err(|_| "failed to create DHCP UDP socket".to_string())?;
    socket
        .bind_interface(interface)
        .map_err(|_| format!("failed to bind DHCP socket to {interface}"))?;
    socket
        .bind_inet(Inet4SocketAddress::new([0, 0, 0, 0], CLIENT_PORT))
        .map_err(|_| "failed to bind DHCP client port 68".to_string())?;
    socket
        .set_nonblocking(true)
        .map_err(|_| "failed to make DHCP socket non-blocking".to_string())?;

    let destination =
        SocketAddress::Inet(Inet4SocketAddress::new([255, 255, 255, 255], SERVER_PORT));
    let attempts = attempts.max(1);
    for attempt in 0..attempts {
        let transaction_id =
            scarlet_dhcp::transaction_id(mac_address, attempt, monotonic_time_ns());
        let discover = scarlet_dhcp::discover(transaction_id, mac_address);
        socket
            .sendto(&discover, &destination)
            .map_err(|_| "failed to send DHCPDISCOVER".to_string())?;

        let Some(offer) = wait_for_reply(
            &socket,
            transaction_id,
            mac_address,
            MessageType::Offer,
            timeout_ms,
        )?
        else {
            continue;
        };
        if scarlet_dhcp::is_invalid_unicast(offer.offered_address)
            || scarlet_dhcp::is_invalid_unicast(offer.server_address)
        {
            continue;
        }

        let request = scarlet_dhcp::request(
            transaction_id,
            mac_address,
            offer.offered_address,
            offer.server_address,
        );
        socket
            .sendto(&request, &destination)
            .map_err(|_| "failed to send DHCPREQUEST".to_string())?;

        let Some(ack) = wait_for_reply(
            &socket,
            transaction_id,
            mac_address,
            MessageType::Ack,
            timeout_ms,
        )?
        else {
            continue;
        };
        return Ok(scarlet_dhcp::Lease::from_offer(offer, ack).into());
    }

    Err(format!(
        "no DHCP lease received after {attempts} attempt(s)"
    ))
}

/// Renew or rebind an existing DHCPv4 lease.
///
/// # Arguments
///
/// * `interface` - Interface that owns the lease.
/// * `mac_address` - Interface MAC address.
/// * `lease` - Current lease whose values are used when an ACK omits options.
/// * `timeout_ms` - Time to wait for an acknowledgement.
/// * `rebind` - Send a broadcast request instead of a unicast renewal.
///
/// # Returns
///
/// The refreshed lease on DHCPACK, or an error on timeout, DHCPNAK, or socket
/// failure.
pub fn renew(
    interface: &str,
    mac_address: [u8; 6],
    lease: &DhcpLease,
    timeout_ms: u64,
    rebind: bool,
) -> Result<DhcpLease, RenewalError> {
    let socket = Socket::new_with_domain(
        SocketDomain::Inet4,
        SocketType::Datagram,
        SocketProtocol::Udp,
    )
    .map_err(|_| RenewalError::other("failed to create DHCP renewal socket"))?;
    socket.bind_interface(interface).map_err(|_| {
        RenewalError::other(format!("failed to bind DHCP renewal socket to {interface}"))
    })?;
    socket
        .bind_inet(Inet4SocketAddress::new(lease.address.0, CLIENT_PORT))
        .map_err(|_| RenewalError::other("failed to bind DHCP renewal client port"))?;
    socket
        .set_nonblocking(true)
        .map_err(|_| RenewalError::other("failed to make DHCP renewal socket non-blocking"))?;

    let transaction_id =
        scarlet_dhcp::transaction_id(mac_address, lease.lease_time_secs, monotonic_time_ns());
    let request = scarlet_dhcp::renew_request(transaction_id, mac_address, lease.address.0);
    let destination_address = if rebind {
        [255, 255, 255, 255]
    } else {
        lease.server_identifier.0
    };
    socket
        .sendto(
            &request,
            &SocketAddress::Inet(Inet4SocketAddress::new(destination_address, SERVER_PORT)),
        )
        .map_err(|_| RenewalError::other("failed to send DHCP lease renewal"))?;

    let reply = wait_for_reply(
        &socket,
        transaction_id,
        mac_address,
        MessageType::Ack,
        timeout_ms,
    )
    .map_err(|message| RenewalError {
        rejected: message == DHCP_REJECTED_MESSAGE,
        message,
    })?;
    let Some(ack) = reply else {
        return Err(RenewalError::other("DHCP lease renewal timed out"));
    };
    Ok(lease.to_shared().renewed(ack).into())
}

fn wait_for_reply(
    socket: &Socket,
    transaction_id: u32,
    mac_address: [u8; 6],
    expected: MessageType,
    timeout_ms: u64,
) -> Result<Option<Reply>, String> {
    let deadline = monotonic_time_ns().saturating_add(timeout_ms.saturating_mul(1_000_000));
    let mut buffer = [0u8; MAX_MESSAGE_LEN];
    loop {
        match socket.recvfrom(&mut buffer) {
            Ok((length, _)) => {
                if let Some(reply) =
                    scarlet_dhcp::parse_reply(&buffer[..length], transaction_id, mac_address)
                {
                    if reply.message_type == MessageType::Nak {
                        return Err(DHCP_REJECTED_MESSAGE.to_string());
                    }
                    if reply.message_type == expected {
                        return Ok(Some(reply));
                    }
                }
            }
            Err(SocketError::WouldBlock) => {}
            Err(_) => return Err("failed to receive DHCP response".to_string()),
        }

        if monotonic_time_ns() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
    }
}
