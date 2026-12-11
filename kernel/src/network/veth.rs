//! Virtual Ethernet pairs.
//!
//! A veth pair is a point-to-point Ethernet link between two network domains,
//! usually the root network and a container's domain. A frame sent on one end
//! is received on the other through the shared ingress queue, so delivery
//! always runs in task context and never re-enters the sending stack.
//!
//! Each end is owned by the domain it is registered in. When one domain goes
//! away its end is dropped, and the surviving end is removed from its own
//! domain by the ingress worker, outside whatever context dropped the domain.

use alloc::{
    collections::VecDeque,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicU32, Ordering};

use crate::device::network::{DevicePacket, MacAddress};
use crate::network::ipv4::Ipv4Address;
use crate::network::{InterfaceStats, NetworkInterface, NetworkManager};
use crate::sync::IrqSpinLock;

/// Locally administered, unicast prefix for veth MAC addresses.
const MAC_PREFIX: [u8; 2] = [0x02, 0x53];

static NEXT_MAC: AtomicU32 = AtomicU32::new(1);

/// Ends whose peer was dropped, waiting to leave their domain.
static DETACHED: IrqSpinLock<VecDeque<Weak<VethInterface>>> = IrqSpinLock::new(VecDeque::new());

/// One end of a veth pair.
pub struct VethInterface {
    name: Arc<str>,
    mac: MacAddress,
    ip_address: IrqSpinLock<Option<Ipv4Address>>,
    /// Domain this end is registered in.
    owner: Weak<NetworkManager>,
    /// The other end. Each end is owned by its own domain.
    peer: Weak<VethInterface>,
    stats: IrqSpinLock<InterfaceStats>,
}

fn next_mac() -> MacAddress {
    let id = NEXT_MAC.fetch_add(1, Ordering::Relaxed).to_be_bytes();
    MacAddress::new([MAC_PREFIX[0], MAC_PREFIX[1], id[0], id[1], id[2], id[3]])
}

impl VethInterface {
    fn new(name: &str, owner: &Arc<NetworkManager>, peer: Weak<VethInterface>) -> Self {
        Self {
            name: Arc::from(name),
            mac: next_mac(),
            ip_address: IrqSpinLock::new(None),
            owner: Arc::downgrade(owner),
            peer,
            stats: IrqSpinLock::new(InterfaceStats::default()),
        }
    }

    /// The other end of the pair, while it exists.
    pub fn peer(&self) -> Option<Arc<VethInterface>> {
        self.peer.upgrade()
    }

    /// The domain this end is registered in, while it exists.
    pub fn owner(&self) -> Option<Arc<NetworkManager>> {
        self.owner.upgrade()
    }
}

/// Create a veth pair with one end in each of two network domains.
///
/// # Arguments
///
/// * `first` - Domain that receives the end named `first_name`.
/// * `first_name` - Interface name of the first end.
/// * `second` - Domain that receives the end named `second_name`. It may be
///   `first`, if the names differ.
/// * `second_name` - Interface name of the second end.
///
/// # Returns
///
/// Both ends once they are registered, with no IPv4 configuration. On error
/// neither end is registered.
pub fn create_pair(
    first: &Arc<NetworkManager>,
    first_name: &str,
    second: &Arc<NetworkManager>,
    second_name: &str,
) -> Result<(Arc<VethInterface>, Arc<VethInterface>), &'static str> {
    if Arc::ptr_eq(first, second) && first_name == second_name {
        return Err("Interface already registered");
    }
    let mut second_end = None;
    let first_end = Arc::new_cyclic(|first_weak| {
        let end = Arc::new(VethInterface::new(second_name, second, first_weak.clone()));
        let peer = Arc::downgrade(&end);
        second_end = Some(end);
        VethInterface::new(first_name, first, peer)
    });
    let second_end = second_end.expect("second veth end is created with the first");

    attach(first, &first_end)?;
    if let Err(error) = attach(second, &second_end) {
        detach(first, &first_end);
        return Err(error);
    }
    Ok((first_end, second_end))
}

fn attach(network: &Arc<NetworkManager>, end: &Arc<VethInterface>) -> Result<(), &'static str> {
    let interface: Arc<dyn NetworkInterface> = end.clone();
    network.register_interface(&end.name, interface.clone())?;
    if let Some(layer) = network.get_layer("ethernet")
        && let Some(ethernet) = layer
            .as_any()
            .downcast_ref::<crate::network::ethernet::EthernetLayer>()
    {
        ethernet.register_interface(&end.name, end.mac, interface);
    }
    Ok(())
}

/// Remove `end` from `network`, unless the name now belongs to another link.
fn detach(network: &NetworkManager, end: &VethInterface) {
    let registered = network.get_interface(&end.name).is_some_and(|interface| {
        core::ptr::addr_eq(Arc::as_ptr(&interface), end as *const VethInterface)
    });
    if registered {
        network.unregister_interface(&end.name);
    }
}

/// Remove the ends whose peers were dropped. Runs in the ingress worker.
pub(crate) fn retire_detached() {
    loop {
        let Some(end) = DETACHED.lock().pop_front() else {
            return;
        };
        if let Some(end) = end.upgrade()
            && let Some(network) = end.owner()
        {
            detach(&network, &end);
        }
    }
}

impl Drop for VethInterface {
    fn drop(&mut self) {
        // Removing the survivor takes its domain's locks, so leave it to the
        // ingress worker instead of whatever context dropped this end.
        if self.peer.strong_count() > 0 {
            DETACHED.lock().push_back(self.peer.clone());
            crate::network::receive::wake_rx_worker();
        }
    }
}

impl NetworkInterface for VethInterface {
    fn name(&self) -> &str {
        &self.name
    }

    fn mac_address(&self) -> MacAddress {
        self.mac
    }

    fn link_kind(&self) -> u8 {
        scarlet_abi::network::LINK_KIND_VETH
    }

    fn link_state(&self) -> u8 {
        if self.peer.strong_count() > 0 {
            scarlet_abi::network::LINK_UP
        } else {
            scarlet_abi::network::LINK_DOWN
        }
    }

    fn receive_packet(&self, packet: &DevicePacket) {
        // Deliver into this end's own domain, not the root network.
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        {
            let mut stats = self.stats.lock();
            stats.rx_packets += 1;
            stats.rx_bytes += packet.len as u64;
        }
        owner.deliver_received_packet(&self.name, packet);
    }

    fn ip_address(&self) -> Option<Ipv4Address> {
        *self.ip_address.lock()
    }

    fn set_ip_address(&self, ip: Ipv4Address) {
        *self.ip_address.lock() = Some(ip);
    }

    fn clear_ip_address(&self) {
        *self.ip_address.lock() = None;
    }

    fn send(&self, mut packet: DevicePacket) -> Result<(), &'static str> {
        let peer = self.peer.upgrade().ok_or("veth: peer removed")?;
        let network = peer.owner.upgrade().ok_or("veth: peer network removed")?;
        // The sender's link incarnation means nothing on the other end.
        packet.link_token = None;
        let len = packet.len as u64;
        let delivered = crate::network::receive::enqueue_rx_packets_in(
            &network,
            peer.name.clone(),
            vec![packet],
        );
        let mut stats = self.stats.lock();
        if delivered == 0 {
            stats.drops += 1;
        } else {
            stats.tx_packets += 1;
            stats.tx_bytes += len;
        }
        Ok(())
    }

    fn poll(&self) -> Result<Vec<DevicePacket>, &'static str> {
        Ok(Vec::new())
    }

    fn stats(&self) -> InterfaceStats {
        self.stats.lock().clone()
    }
}

impl core::fmt::Debug for VethInterface {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VethInterface")
            .field("name", &self.name)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::socket::{Inet4SocketAddress, SocketAddress, SocketControl, SocketObject};
    use crate::network::udp::UdpLayer;
    use crate::object::capability::Selectable;

    fn udp_socket(network: &NetworkManager) -> Arc<crate::network::udp::UdpSocket> {
        let layer = network.get_layer("udp").unwrap();
        layer
            .as_any()
            .downcast_ref::<UdpLayer>()
            .unwrap()
            .create_socket()
    }

    fn drain_ingress() {
        while crate::network::receive::drain_queued_rx_packets(64) > 0 {}
    }

    fn configure(network: &NetworkManager, name: &str, address: [u8; 4]) {
        crate::network::config::configure_interface_ipv4(
            network,
            name,
            Ipv4Address::from_bytes(address),
            Ipv4Address::new(255, 255, 255, 0),
            None,
            100,
            true,
        )
        .unwrap();
    }

    #[test_case]
    fn a_veth_pair_carries_udp_between_two_domains() {
        let outer = NetworkManager::new_domain();
        let inner = NetworkManager::new_domain();
        let (outer_end, inner_end) = create_pair(&outer, "vethtest0", &inner, "eth0").unwrap();
        assert!(Arc::ptr_eq(&outer_end.peer().unwrap(), &inner_end));
        assert!(outer.get_interface("vethtest0").is_some());
        assert!(inner.get_interface("eth0").is_some());
        assert!(outer.get_interface("eth0").is_none());
        configure(&outer, "vethtest0", [10, 200, 0, 1]);
        configure(&inner, "eth0", [10, 200, 0, 2]);

        let server = udp_socket(&inner);
        SocketControl::bind(
            server.as_ref(),
            &SocketAddress::Inet(Inet4SocketAddress::new([10, 200, 0, 2], 5300)),
        )
        .unwrap();
        server.set_nonblocking(true);
        let client = udp_socket(&outer);
        client.set_nonblocking(true);

        let destination = SocketAddress::Inet(Inet4SocketAddress::new([10, 200, 0, 2], 5300));
        // The first datagram waits on ARP resolution across the link.
        assert_eq!(client.sendto(b"hello", &destination, 0), Ok(5));
        drain_ingress();

        let mut buffer = [0u8; 16];
        let (count, source) = server.recvfrom(&mut buffer, 0).unwrap();
        assert_eq!(&buffer[..count], b"hello");
        let SocketAddress::Inet(source_address) = source else {
            panic!("UDP source must be IPv4");
        };
        assert_eq!(source_address.addr, [10, 200, 0, 1]);

        assert_eq!(server.sendto(b"back", &source, 0), Ok(4));
        drain_ingress();
        let (count, _) = client.recvfrom(&mut buffer, 0).unwrap();
        assert_eq!(&buffer[..count], b"back");
        assert!(outer_end.stats().tx_packets >= 2);
    }

    #[test_case]
    fn removing_a_domain_removes_the_veth_end_left_behind() {
        let outer = NetworkManager::new_domain();
        let inner = NetworkManager::new_domain();
        let (outer_end, inner_end) = create_pair(&outer, "vethtest1", &inner, "eth0").unwrap();
        assert_eq!(outer_end.link_state(), scarlet_abi::network::LINK_UP);
        drop((outer_end, inner_end));

        drop(inner);
        let survivor = outer.get_interface("vethtest1").unwrap();
        assert_eq!(survivor.link_state(), scarlet_abi::network::LINK_DOWN);
        drop(survivor);
        drain_ingress();
        assert!(outer.get_interface("vethtest1").is_none());
    }

    #[test_case]
    fn a_failed_pair_registers_neither_end() {
        let outer = NetworkManager::new_domain();
        let inner = NetworkManager::new_domain();
        let (_first, _second) = create_pair(&outer, "vethtest2", &inner, "eth0").unwrap();
        // The inner name is taken, so the new outer end is withdrawn again.
        assert!(create_pair(&outer, "vethtest3", &inner, "eth0").is_err());
        assert!(outer.get_interface("vethtest3").is_none());
        assert!(Arc::ptr_eq(
            &outer.get_interface("vethtest2").unwrap(),
            &(_first.clone() as Arc<dyn NetworkInterface>)
        ));
        assert!(create_pair(&outer, "same0", &outer, "same0").is_err());
    }
}
