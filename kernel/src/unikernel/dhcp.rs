//! Address configuration by DHCP for a unikernel (`ip=dhcp`).
//!
//! The full system leaves DHCP to `netcfgd`. A unikernel has only its
//! application, so the kernel asks once for a lease before the application
//! starts and installs the address, mask and router it is given. The lease is
//! not renewed. The messages are those of `netcfgd`, from `scarlet-dhcp`.

use alloc::vec;

use scarlet_dhcp::{CLIENT_PORT, Lease, MAX_MESSAGE_LEN, MessageType, Reply, SERVER_PORT};

use crate::network::ipv4::Ipv4Address;
use crate::network::socket::{Inet4SocketAddress, SocketAddress, SocketControl, SocketObject};
use crate::network::{NetworkManager, SocketError};
use crate::object::capability::Selectable;

const ATTEMPTS: u32 = 4;
const REPLY_TIMEOUT_NS: u64 = 2_000_000_000;

/// Why no reply of the expected kind arrived.
enum NoReply {
    TimedOut,
    Rejected,
    Failed,
}

/// Wait for a reply of `kind` to `transaction`.
fn wait_for(
    socket: &dyn SocketObject,
    kind: MessageType,
    transaction: u32,
    mac: [u8; 6],
) -> Result<Reply, NoReply> {
    let deadline = crate::timer::get_time_ns().saturating_add(REPLY_TIMEOUT_NS);
    let mut buffer = vec![0u8; MAX_MESSAGE_LEN];
    while crate::timer::get_time_ns() < deadline {
        match socket.recvfrom(&mut buffer, 0) {
            Ok((length, _)) => match scarlet_dhcp::parse_reply(&buffer[..length], transaction, mac)
            {
                Some(reply) if reply.message_type == MessageType::Nak => {
                    return Err(NoReply::Rejected);
                }
                Some(reply) if reply.message_type == kind => return Ok(reply),
                _ => {}
            },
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
            Err(_) => return Err(NoReply::Failed),
        }
    }
    Err(NoReply::TimedOut)
}

/// Discover a server and request the address it offers.
fn acquire(socket: &dyn SocketObject, mac: [u8; 6], attempt: u32) -> Result<Lease, NoReply> {
    let server = SocketAddress::Inet(Inet4SocketAddress::new([255; 4], SERVER_PORT));
    let transaction = scarlet_dhcp::transaction_id(mac, attempt, crate::timer::get_time_ns());
    socket
        .sendto(&scarlet_dhcp::discover(transaction, mac), &server, 0)
        .map_err(|_| NoReply::Failed)?;
    let offer = wait_for(socket, MessageType::Offer, transaction, mac)?;
    if scarlet_dhcp::is_invalid_unicast(offer.offered_address)
        || scarlet_dhcp::is_invalid_unicast(offer.server_address)
    {
        return Err(NoReply::TimedOut);
    }
    let request = scarlet_dhcp::request(
        transaction,
        mac,
        offer.offered_address,
        offer.server_address,
    );
    socket
        .sendto(&request, &server, 0)
        .map_err(|_| NoReply::Failed)?;
    let ack = wait_for(socket, MessageType::Ack, transaction, mac)?;
    Ok(Lease::from_offer(offer, ack))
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

    let mut lease = None;
    for attempt in 0..ATTEMPTS {
        match acquire(&*socket, mac, attempt) {
            Ok(acquired) => {
                lease = Some(acquired);
                break;
            }
            Err(NoReply::TimedOut | NoReply::Rejected) => {}
            Err(NoReply::Failed) => break,
        }
    }
    drop(socket);
    let Some(lease) = lease else {
        crate::println!("[dhcp] {}: no lease", name);
        return;
    };
    match crate::network::config::configure_interface_ipv4(
        network,
        name,
        Ipv4Address::from_bytes(lease.address),
        Ipv4Address::from_bytes(lease.netmask),
        lease.gateway.map(Ipv4Address::from_bytes),
        0,
        true,
    ) {
        Ok(()) => {
            let [a, b, c, d] = lease.address;
            crate::println!("[dhcp] {}: {}.{}.{}.{}", name, a, b, c, d);
        }
        Err(error) => crate::println!("[dhcp] {}: {}", name, error),
    }
}
