//! DHCPv4 client messages.
//!
//! Builds the messages a client sends, reads the replies it receives and
//! turns an offer and its acknowledgement into a lease. Sending, waiting and
//! installing the lease belong to the caller: `netcfgd` in the full system,
//! the kernel's `ip=dhcp` in a unikernel. The crate is `no_std` and uses
//! `alloc` only for the messages and the lease's server list and domain name.

#![no_std]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

/// An IPv4 address in network byte order.
pub type Address = [u8; 4];

/// The UDP port a client sends from and receives on.
pub const CLIENT_PORT: u16 = 68;
/// The UDP port of a server.
pub const SERVER_PORT: u16 = 67;
/// The largest reply a client needs to read.
pub const MAX_MESSAGE_LEN: usize = 1_500;

const MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];
const BOOTP_FIXED_LEN: usize = 236;
const OPTIONS_OFFSET: usize = BOOTP_FIXED_LEN + MAGIC_COOKIE.len();
const MIN_MESSAGE_LEN: usize = 300;

const OPTION_PAD: u8 = 0;
const OPTION_SUBNET_MASK: u8 = 1;
const OPTION_ROUTER: u8 = 3;
const OPTION_DNS_SERVER: u8 = 6;
const OPTION_DOMAIN_NAME: u8 = 15;
const OPTION_REQUESTED_IP: u8 = 50;
const OPTION_LEASE_TIME: u8 = 51;
const OPTION_MESSAGE_TYPE: u8 = 53;
const OPTION_SERVER_IDENTIFIER: u8 = 54;
const OPTION_PARAMETER_REQUEST_LIST: u8 = 55;
const OPTION_MAX_MESSAGE_SIZE: u8 = 57;
const OPTION_RENEWAL_TIME: u8 = 58;
const OPTION_REBINDING_TIME: u8 = 59;
const OPTION_CLIENT_IDENTIFIER: u8 = 61;
const OPTION_END: u8 = 255;

/// The DHCP message type (option 53).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageType {
    Discover = 1,
    Offer = 2,
    Request = 3,
    Decline = 4,
    Ack = 5,
    Nak = 6,
    Release = 7,
    Inform = 8,
}

impl MessageType {
    fn from_byte(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Discover,
            2 => Self::Offer,
            3 => Self::Request,
            4 => Self::Decline,
            5 => Self::Ack,
            6 => Self::Nak,
            7 => Self::Release,
            8 => Self::Inform,
            _ => return None,
        })
    }
}

/// A server's reply to this client.
#[derive(Clone, Debug)]
pub struct Reply {
    pub message_type: MessageType,
    /// The address offered or acknowledged (`yiaddr`).
    pub offered_address: Address,
    /// The server identifier, or the boot server address without one.
    pub server_address: Address,
    pub subnet_mask: Option<Address>,
    pub gateway: Option<Address>,
    pub dns_servers: Vec<Address>,
    pub domain_name: Option<String>,
    pub lease_time_secs: Option<u32>,
    pub renewal_time_secs: Option<u32>,
    pub rebinding_time_secs: Option<u32>,
}

/// A configuration leased from a server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub address: Address,
    pub netmask: Address,
    pub gateway: Option<Address>,
    /// DNS servers in the server's order of preference.
    pub dns_servers: Vec<Address>,
    pub domain_name: Option<String>,
    pub server_identifier: Address,
    pub lease_time_secs: u32,
    pub renewal_time_secs: u32,
    pub rebinding_time_secs: u32,
}

/// A transaction ID from the hardware address, a clock reading and the
/// attempt number, so that retries and restarts differ.
pub fn transaction_id(mac_address: [u8; 6], attempt: u32, now_ns: u64) -> u32 {
    let mac_mix = u32::from_be_bytes([
        mac_address[2],
        mac_address[3],
        mac_address[4],
        mac_address[5],
    ]);
    (now_ns as u32)
        .rotate_left(13)
        .wrapping_add((now_ns >> 32) as u32)
        ^ mac_mix
        ^ attempt.wrapping_mul(0x9e37_79b9)
}

/// DHCPDISCOVER, broadcast to find servers.
pub fn discover(transaction_id: u32, mac_address: [u8; 6]) -> Vec<u8> {
    let mut packet = boot_request(transaction_id, mac_address);
    push_option(
        &mut packet,
        OPTION_MESSAGE_TYPE,
        &[MessageType::Discover as u8],
    );
    push_client_identifier(&mut packet, mac_address);
    push_common_request_options(&mut packet);
    finish_options(&mut packet);
    packet
}

/// DHCPREQUEST for an address `server_identifier` offered.
pub fn request(
    transaction_id: u32,
    mac_address: [u8; 6],
    requested_address: Address,
    server_identifier: Address,
) -> Vec<u8> {
    let mut packet = boot_request(transaction_id, mac_address);
    push_option(
        &mut packet,
        OPTION_MESSAGE_TYPE,
        &[MessageType::Request as u8],
    );
    push_option(&mut packet, OPTION_REQUESTED_IP, &requested_address);
    push_option(&mut packet, OPTION_SERVER_IDENTIFIER, &server_identifier);
    push_client_identifier(&mut packet, mac_address);
    push_common_request_options(&mut packet);
    finish_options(&mut packet);
    packet
}

/// DHCPREQUEST that renews or rebinds the lease on `current_address`.
pub fn renew_request(
    transaction_id: u32,
    mac_address: [u8; 6],
    current_address: Address,
) -> Vec<u8> {
    let mut packet = boot_request(transaction_id, mac_address);
    // The client has an address: no broadcast flag, and `ciaddr` set.
    packet[10..12].copy_from_slice(&0u16.to_be_bytes());
    packet[12..16].copy_from_slice(&current_address);
    push_option(
        &mut packet,
        OPTION_MESSAGE_TYPE,
        &[MessageType::Request as u8],
    );
    push_client_identifier(&mut packet, mac_address);
    push_common_request_options(&mut packet);
    finish_options(&mut packet);
    packet
}

fn boot_request(transaction_id: u32, mac_address: [u8; 6]) -> Vec<u8> {
    let mut packet = vec![0u8; OPTIONS_OFFSET];
    packet[0] = 1; // BOOTREQUEST
    packet[1] = 1; // Ethernet
    packet[2] = mac_address.len() as u8;
    packet[4..8].copy_from_slice(&transaction_id.to_be_bytes());
    // Without an address the client cannot receive a unicast reply.
    packet[10..12].copy_from_slice(&0x8000u16.to_be_bytes());
    packet[28..34].copy_from_slice(&mac_address);
    packet[BOOTP_FIXED_LEN..OPTIONS_OFFSET].copy_from_slice(&MAGIC_COOKIE);
    packet
}

fn push_client_identifier(packet: &mut Vec<u8>, mac_address: [u8; 6]) {
    let mut client_identifier = [0u8; 7];
    client_identifier[0] = 1;
    client_identifier[1..].copy_from_slice(&mac_address);
    push_option(packet, OPTION_CLIENT_IDENTIFIER, &client_identifier);
}

fn push_common_request_options(packet: &mut Vec<u8>) {
    push_option(
        packet,
        OPTION_PARAMETER_REQUEST_LIST,
        &[
            OPTION_SUBNET_MASK,
            OPTION_ROUTER,
            OPTION_DNS_SERVER,
            OPTION_DOMAIN_NAME,
            OPTION_LEASE_TIME,
            OPTION_SERVER_IDENTIFIER,
            OPTION_RENEWAL_TIME,
            OPTION_REBINDING_TIME,
        ],
    );
    push_option(packet, OPTION_MAX_MESSAGE_SIZE, &576u16.to_be_bytes());
}

fn push_option(packet: &mut Vec<u8>, code: u8, value: &[u8]) {
    packet.push(code);
    packet.push(value.len() as u8);
    packet.extend_from_slice(value);
}

fn finish_options(packet: &mut Vec<u8>) {
    packet.push(OPTION_END);
    if packet.len() < MIN_MESSAGE_LEN {
        packet.resize(MIN_MESSAGE_LEN, 0);
    }
}

/// Read `packet` as a reply to `transaction_id` for `mac_address`.
///
/// Returns `None` for anything else, including a malformed reply. Values that
/// cannot be used, such as a mask that is not contiguous or a router at the
/// broadcast address, are left out.
pub fn parse_reply(packet: &[u8], transaction_id: u32, mac_address: [u8; 6]) -> Option<Reply> {
    if packet.len() < OPTIONS_OFFSET
        || packet[0] != 2
        || packet[1] != 1
        || packet[2] < mac_address.len() as u8
        || packet[4..8] != transaction_id.to_be_bytes()
        || packet[28..34] != mac_address
        || packet[BOOTP_FIXED_LEN..OPTIONS_OFFSET] != MAGIC_COOKIE
    {
        return None;
    }

    let offered_address = address_from_slice(&packet[16..20])?;
    let boot_server = address_from_slice(&packet[20..24])?;
    let mut message_type = None;
    let mut subnet_mask = None;
    let mut gateway = None;
    let mut dns_servers = Vec::new();
    let mut domain_name = None;
    let mut server_identifier = None;
    let mut lease_time_secs = None;
    let mut renewal_time_secs = None;
    let mut rebinding_time_secs = None;
    let mut offset = OPTIONS_OFFSET;

    while offset < packet.len() {
        let code = packet[offset];
        offset += 1;
        if code == OPTION_PAD {
            continue;
        }
        if code == OPTION_END {
            break;
        }
        let length = *packet.get(offset)? as usize;
        offset += 1;
        let end = offset.checked_add(length)?;
        let value = packet.get(offset..end)?;
        offset = end;

        match code {
            OPTION_MESSAGE_TYPE if value.len() == 1 => {
                message_type = MessageType::from_byte(value[0]);
            }
            OPTION_SUBNET_MASK if value.len() == 4 => {
                subnet_mask = address_from_slice(value).filter(|mask| is_valid_netmask(*mask));
            }
            OPTION_ROUTER if value.len() >= 4 => {
                gateway =
                    address_from_slice(&value[..4]).filter(|address| !is_invalid_unicast(*address));
            }
            OPTION_DNS_SERVER => {
                for address in value.chunks_exact(4) {
                    if let Some(address) = address_from_slice(address)
                        && !is_invalid_unicast(address)
                        && !dns_servers.contains(&address)
                    {
                        dns_servers.push(address);
                    }
                }
            }
            OPTION_DOMAIN_NAME => {
                if let Ok(value) = core::str::from_utf8(value)
                    && !value.is_empty()
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
                {
                    domain_name = Some(value.to_string());
                }
            }
            OPTION_SERVER_IDENTIFIER if value.len() == 4 => {
                server_identifier = address_from_slice(value);
            }
            OPTION_LEASE_TIME if value.len() == 4 => {
                lease_time_secs = u32_from_slice(value);
            }
            OPTION_RENEWAL_TIME if value.len() == 4 => {
                renewal_time_secs = u32_from_slice(value);
            }
            OPTION_REBINDING_TIME if value.len() == 4 => {
                rebinding_time_secs = u32_from_slice(value);
            }
            _ => {}
        }
    }

    Some(Reply {
        message_type: message_type?,
        offered_address,
        server_address: server_identifier.unwrap_or(boot_server),
        subnet_mask,
        gateway,
        dns_servers,
        domain_name,
        lease_time_secs,
        renewal_time_secs,
        rebinding_time_secs,
    })
}

impl Lease {
    /// The lease an offer and its acknowledgement describe. The
    /// acknowledgement's values win; the offer fills in what it leaves out.
    pub fn from_offer(offer: Reply, ack: Reply) -> Self {
        let address = if is_invalid_unicast(ack.offered_address) {
            offer.offered_address
        } else {
            ack.offered_address
        };
        let (lease_time_secs, renewal_time_secs, rebinding_time_secs) = lease_times(
            ack.lease_time_secs
                .or(offer.lease_time_secs)
                .unwrap_or(3_600),
            ack.renewal_time_secs.or(offer.renewal_time_secs),
            ack.rebinding_time_secs.or(offer.rebinding_time_secs),
        );
        Self {
            address,
            netmask: ack
                .subnet_mask
                .or(offer.subnet_mask)
                .unwrap_or_else(|| classful_netmask(address)),
            gateway: ack.gateway.or(offer.gateway),
            dns_servers: if ack.dns_servers.is_empty() {
                offer.dns_servers
            } else {
                ack.dns_servers
            },
            domain_name: ack.domain_name.or(offer.domain_name),
            server_identifier: if is_invalid_unicast(ack.server_address) {
                offer.server_address
            } else {
                ack.server_address
            },
            lease_time_secs,
            renewal_time_secs,
            rebinding_time_secs,
        }
    }

    /// This lease as a renewal's acknowledgement changes it.
    pub fn renewed(&self, ack: Reply) -> Self {
        let address = if is_invalid_unicast(ack.offered_address) {
            self.address
        } else {
            ack.offered_address
        };
        let (lease_time_secs, renewal_time_secs, rebinding_time_secs) = lease_times(
            ack.lease_time_secs.unwrap_or(self.lease_time_secs),
            ack.renewal_time_secs,
            ack.rebinding_time_secs,
        );
        Self {
            address,
            netmask: ack.subnet_mask.unwrap_or(self.netmask),
            gateway: ack.gateway.or(self.gateway),
            dns_servers: if ack.dns_servers.is_empty() {
                self.dns_servers.clone()
            } else {
                ack.dns_servers
            },
            domain_name: ack.domain_name.or_else(|| self.domain_name.clone()),
            server_identifier: if is_invalid_unicast(ack.server_address) {
                self.server_identifier
            } else {
                ack.server_address
            },
            lease_time_secs,
            renewal_time_secs,
            rebinding_time_secs,
        }
    }
}

/// The lease time and the renewal (T1) and rebinding (T2) times, with
/// RFC 2131's defaults of half and seven eighths of the lease, and
/// T1 <= T2 <= lease.
fn lease_times(lease: u32, renewal: Option<u32>, rebinding: Option<u32>) -> (u32, u32, u32) {
    let lease = lease.max(1);
    let renewal = renewal.unwrap_or(lease / 2).min(lease);
    let rebinding = rebinding
        .unwrap_or(lease.saturating_mul(7) / 8)
        .max(renewal)
        .min(lease);
    (lease, renewal, rebinding)
}

fn address_from_slice(value: &[u8]) -> Option<Address> {
    value.try_into().ok()
}

fn u32_from_slice(value: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(value.try_into().ok()?))
}

fn classful_netmask(address: Address) -> Address {
    match address[0] {
        0..=127 => [255, 0, 0, 0],
        128..=191 => [255, 255, 0, 0],
        _ => [255, 255, 255, 0],
    }
}

/// Whether `address` is 0.0.0.0 or 255.255.255.255, which no host has.
pub fn is_invalid_unicast(address: Address) -> bool {
    address == [0; 4] || address == [255; 4]
}

fn is_valid_netmask(mask: Address) -> bool {
    let bits = u32::from_be_bytes(mask);
    bits.leading_ones() + bits.trailing_zeros() == u32::BITS
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
    const XID: u32 = 0x1234_5678;

    /// A server reply as QEMU's user network sends it.
    fn reply(kind: MessageType, options: &[u8]) -> Vec<u8> {
        let mut packet = vec![0u8; OPTIONS_OFFSET];
        packet[0] = 2;
        packet[1] = 1;
        packet[2] = 6;
        packet[4..8].copy_from_slice(&XID.to_be_bytes());
        packet[16..20].copy_from_slice(&[10, 0, 2, 15]);
        packet[28..34].copy_from_slice(&MAC);
        packet[BOOTP_FIXED_LEN..OPTIONS_OFFSET].copy_from_slice(&MAGIC_COOKIE);
        packet.extend_from_slice(&[OPTION_MESSAGE_TYPE, 1, kind as u8]);
        packet.extend_from_slice(options);
        packet.push(OPTION_END);
        packet
    }

    #[rustfmt::skip]
    const OFFER_OPTIONS: &[u8] = &[
        OPTION_SERVER_IDENTIFIER, 4, 10, 0, 2, 2,
        OPTION_SUBNET_MASK, 4, 255, 255, 255, 0,
        OPTION_ROUTER, 4, 10, 0, 2, 2,
        OPTION_DNS_SERVER, 8, 10, 0, 2, 3, 10, 0, 2, 3,
        OPTION_LEASE_TIME, 4, 0, 1, 0x51, 0x80,
    ];

    #[test]
    fn discover_is_a_broadcast_request_with_the_hardware_address() {
        let packet = discover(XID, MAC);
        assert_eq!(packet.len(), MIN_MESSAGE_LEN);
        assert_eq!(packet[0], 1);
        assert_eq!(&packet[4..8], &XID.to_be_bytes());
        assert_eq!(&packet[10..12], &[0x80, 0]);
        assert_eq!(&packet[28..34], &MAC);
        assert_eq!(
            &packet[OPTIONS_OFFSET..OPTIONS_OFFSET + 3],
            &[OPTION_MESSAGE_TYPE, 1, 1]
        );
    }

    #[test]
    fn request_names_the_address_and_the_server() {
        let packet = request(XID, MAC, [10, 0, 2, 15], [10, 0, 2, 2]);
        let options = &packet[OPTIONS_OFFSET..];
        assert_eq!(&options[..3], &[OPTION_MESSAGE_TYPE, 1, 3]);
        assert_eq!(&options[3..9], &[OPTION_REQUESTED_IP, 4, 10, 0, 2, 15]);
        assert_eq!(&options[9..15], &[OPTION_SERVER_IDENTIFIER, 4, 10, 0, 2, 2]);
    }

    #[test]
    fn renewal_is_unicast_from_the_current_address() {
        let packet = renew_request(XID, MAC, [10, 0, 2, 15]);
        assert_eq!(&packet[10..12], &[0, 0]);
        assert_eq!(&packet[12..16], &[10, 0, 2, 15]);
    }

    #[test]
    fn an_offer_is_read() {
        let offer = parse_reply(&reply(MessageType::Offer, OFFER_OPTIONS), XID, MAC).unwrap();
        assert_eq!(offer.message_type, MessageType::Offer);
        assert_eq!(offer.offered_address, [10, 0, 2, 15]);
        assert_eq!(offer.server_address, [10, 0, 2, 2]);
        assert_eq!(offer.subnet_mask, Some([255, 255, 255, 0]));
        assert_eq!(offer.gateway, Some([10, 0, 2, 2]));
        assert_eq!(offer.dns_servers, vec![[10, 0, 2, 3]]);
        assert_eq!(offer.lease_time_secs, Some(86_400));
    }

    #[test]
    fn replies_to_others_are_ignored() {
        let packet = reply(MessageType::Offer, OFFER_OPTIONS);
        assert!(parse_reply(&packet, XID + 1, MAC).is_none());
        assert!(parse_reply(&packet, XID, [0; 6]).is_none());
        assert!(parse_reply(&packet[..OPTIONS_OFFSET - 1], XID, MAC).is_none());
    }

    #[test]
    fn unusable_values_are_left_out() {
        let packet = reply(
            MessageType::Offer,
            &[
                OPTION_SUBNET_MASK,
                4,
                255,
                0,
                255,
                0,
                OPTION_ROUTER,
                4,
                255,
                255,
                255,
                255,
            ],
        );
        let offer = parse_reply(&packet, XID, MAC).unwrap();
        assert_eq!(offer.subnet_mask, None);
        assert_eq!(offer.gateway, None);
    }

    #[test]
    fn a_truncated_option_rejects_the_reply() {
        let mut packet = reply(MessageType::Offer, &[]);
        packet.pop();
        packet.extend_from_slice(&[OPTION_ROUTER, 4, 10]);
        assert!(parse_reply(&packet, XID, MAC).is_none());
    }

    #[test]
    fn the_lease_takes_the_ack_and_fills_in_from_the_offer() {
        let offer = parse_reply(&reply(MessageType::Offer, OFFER_OPTIONS), XID, MAC).unwrap();
        let ack = parse_reply(
            &reply(MessageType::Ack, &[OPTION_LEASE_TIME, 4, 0, 0, 0x0e, 0x10]),
            XID,
            MAC,
        )
        .unwrap();
        let lease = Lease::from_offer(offer, ack);
        assert_eq!(lease.address, [10, 0, 2, 15]);
        assert_eq!(lease.netmask, [255, 255, 255, 0]);
        assert_eq!(lease.gateway, Some([10, 0, 2, 2]));
        assert_eq!(lease.server_identifier, [10, 0, 2, 2]);
        assert_eq!(
            (
                lease.lease_time_secs,
                lease.renewal_time_secs,
                lease.rebinding_time_secs
            ),
            (3_600, 1_800, 3_150)
        );
    }

    #[test]
    fn without_a_mask_the_address_class_decides() {
        let offer = parse_reply(&reply(MessageType::Offer, &[]), XID, MAC).unwrap();
        let ack = offer.clone();
        assert_eq!(Lease::from_offer(offer, ack).netmask, [255, 0, 0, 0]);
    }

    #[test]
    fn a_renewal_keeps_what_the_ack_leaves_out() {
        let offer = parse_reply(&reply(MessageType::Offer, OFFER_OPTIONS), XID, MAC).unwrap();
        let lease = Lease::from_offer(offer.clone(), offer);
        let ack = parse_reply(&reply(MessageType::Ack, &[]), XID, MAC).unwrap();
        let renewed = lease.renewed(ack);
        assert_eq!(renewed.gateway, lease.gateway);
        assert_eq!(renewed.dns_servers, lease.dns_servers);
        assert_eq!(renewed.lease_time_secs, lease.lease_time_secs);
    }
}
