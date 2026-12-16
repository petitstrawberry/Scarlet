//! Address configuration by DHCP for a unikernel (`ip=dhcp`).
//!
//! The full system leaves DHCP to a user program. A unikernel has only its
//! application, so the kernel asks once for a lease before the application
//! starts and installs the address, mask and router it is offered. The lease
//! is not renewed.

use alloc::vec;
use alloc::vec::Vec;

use crate::network::ipv4::Ipv4Address;
use crate::network::socket::{Inet4SocketAddress, SocketAddress, SocketControl, SocketObject};
use crate::network::{NetworkManager, SocketError};
use crate::object::capability::Selectable;

const CLIENT_PORT: u16 = 68;
const SERVER_PORT: u16 = 67;
const MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];
const OPTIONS: usize = 240;

const SUBNET_MASK: u8 = 1;
const ROUTER: u8 = 3;
const REQUESTED_ADDRESS: u8 = 50;
const MESSAGE_TYPE: u8 = 53;
const SERVER_IDENTIFIER: u8 = 54;
const PARAMETER_REQUEST_LIST: u8 = 55;
const END: u8 = 255;

const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;

const ATTEMPTS: u32 = 4;
const REPLY_TIMEOUT_NS: u64 = 2_000_000_000;

struct Reply {
    kind: u8,
    address: [u8; 4],
    mask: Option<[u8; 4]>,
    router: Option<[u8; 4]>,
    server: Option<[u8; 4]>,
}

/// A client message of `kind` with `options` after the message type.
fn message(kind: u8, transaction: u32, mac: &[u8; 6], options: &[u8]) -> Vec<u8> {
    let mut packet = vec![0u8; OPTIONS];
    packet[0] = 1; // BOOTREQUEST
    packet[1] = 1; // Ethernet
    packet[2] = 6;
    packet[4..8].copy_from_slice(&transaction.to_be_bytes());
    // The reply cannot be addressed to this host yet: ask for a broadcast.
    packet[10] = 0x80;
    packet[28..34].copy_from_slice(mac);
    packet[236..240].copy_from_slice(&MAGIC_COOKIE);
    packet.extend_from_slice(&[MESSAGE_TYPE, 1, kind]);
    packet.extend_from_slice(options);
    packet.extend_from_slice(&[PARAMETER_REQUEST_LIST, 2, SUBNET_MASK, ROUTER, END]);
    // The minimum BOOTP message is 300 bytes.
    packet.resize(packet.len().max(300), 0);
    packet
}

fn parse(packet: &[u8], transaction: u32, mac: &[u8; 6]) -> Option<Reply> {
    if packet.len() < OPTIONS
        || packet[0] != 2
        || packet[4..8] != transaction.to_be_bytes()
        || packet[28..34] != *mac
        || packet[236..240] != MAGIC_COOKIE
    {
        return None;
    }
    let mut reply = Reply {
        kind: 0,
        address: packet[16..20].try_into().ok()?,
        mask: None,
        router: None,
        server: None,
    };
    let mut options = &packet[OPTIONS..];
    while let [code, rest @ ..] = options {
        match *code {
            0 => {
                options = rest;
                continue;
            }
            END => break,
            _ => {}
        }
        let [length, rest @ ..] = rest else { break };
        let length = *length as usize;
        if rest.len() < length {
            break;
        }
        let (value, rest) = rest.split_at(length);
        let address = || value.get(..4).and_then(|bytes| bytes.try_into().ok());
        match *code {
            MESSAGE_TYPE => reply.kind = *value.first()?,
            SUBNET_MASK => reply.mask = address(),
            ROUTER => reply.router = address(),
            SERVER_IDENTIFIER => reply.server = address(),
            _ => {}
        }
        options = rest;
    }
    Some(reply)
}

/// Wait for a reply of `kind` to `transaction`.
fn wait_for(
    socket: &dyn SocketObject,
    kind: u8,
    transaction: u32,
    mac: &[u8; 6],
) -> Option<Reply> {
    let deadline = crate::timer::get_time_ns().saturating_add(REPLY_TIMEOUT_NS);
    let mut buffer = vec![0u8; 1500];
    while crate::timer::get_time_ns() < deadline {
        match socket.recvfrom(&mut buffer, 0) {
            Ok((length, _)) => {
                if let Some(reply) = parse(&buffer[..length], transaction, mac)
                    && reply.kind == kind
                {
                    return Some(reply);
                }
            }
            Err(SocketError::WouldBlock) => {
                #[cfg(scheduler)]
                if let Some(task) = crate::task::mytask() {
                    crate::sched::scheduler::schedule(task.get_trapframe());
                }
                #[cfg(not(scheduler))]
                {
                    crate::sync::park::poll_interrupts();
                    core::hint::spin_loop();
                }
            }
            Err(_) => return None,
        }
    }
    None
}

/// Ask for a lease on the default interface and install it.
///
/// Runs as the application task, before the application. Without a lease the
/// interface stays unconfigured and the application starts anyway.
pub(super) fn configure(network: &NetworkManager) {
    let Some(interface) = network.get_default_interface() else {
        crate::println!("[dhcp] no network interface");
        return;
    };
    let name = interface.name();
    let mac = *interface.mac_address().as_bytes();
    let Some(layer) = network.get_layer("udp") else {
        return;
    };
    let socket = layer
        .as_any()
        .downcast_ref::<crate::network::udp::UdpLayer>()
        .expect("udp layer type mismatch")
        .create_socket();
    if socket.bind_interface(name).is_err()
        || socket
            .bind(&SocketAddress::Inet(Inet4SocketAddress::new(
                [0; 4],
                CLIENT_PORT,
            )))
            .is_err()
    {
        crate::println!("[dhcp] cannot bind the client port on {}", name);
        return;
    }
    socket.set_nonblocking(true);
    let server = SocketAddress::Inet(Inet4SocketAddress::new([255; 4], SERVER_PORT));

    for attempt in 0..ATTEMPTS {
        let transaction = u32::from_be_bytes([mac[2], mac[3], mac[4], mac[5]])
            ^ (crate::timer::get_time_ns() as u32).rotate_left(13)
            ^ attempt.wrapping_mul(0x9e37_79b9);
        if socket
            .sendto(&message(DISCOVER, transaction, &mac, &[]), &server, 0)
            .is_err()
        {
            continue;
        }
        let Some(offer) = wait_for(&*socket, OFFER, transaction, &mac) else {
            continue;
        };
        let Some(identifier) = offer.server else {
            continue;
        };
        let mut options = vec![REQUESTED_ADDRESS, 4];
        options.extend_from_slice(&offer.address);
        options.extend_from_slice(&[SERVER_IDENTIFIER, 4]);
        options.extend_from_slice(&identifier);
        if socket
            .sendto(&message(REQUEST, transaction, &mac, &options), &server, 0)
            .is_err()
        {
            continue;
        }
        let Some(ack) = wait_for(&*socket, ACK, transaction, &mac) else {
            continue;
        };
        let address = Ipv4Address::from_bytes(ack.address);
        let mask = Ipv4Address::from_bytes(ack.mask.or(offer.mask).unwrap_or([255, 255, 255, 0]));
        let router = ack.router.or(offer.router).map(Ipv4Address::from_bytes);
        drop(socket);
        match crate::network::config::configure_interface_ipv4(
            network, name, address, mask, router, 0, true,
        ) {
            Ok(()) => {
                let [a, b, c, d] = ack.address;
                crate::println!("[dhcp] {}: {}.{}.{}.{}", name, a, b, c, d);
            }
            Err(error) => crate::println!("[dhcp] {}: {}", name, error),
        }
        return;
    }
    crate::println!("[dhcp] {}: no lease", name);
}
