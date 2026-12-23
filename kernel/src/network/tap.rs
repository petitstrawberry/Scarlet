//! TAP links: Ethernet links whose far end is a program, usually a VMM.
//!
//! A frame that the network sends on the link waits in a queue until the
//! program reads it. One that the program writes enters the network through
//! the shared ingress queue, as from any other link.
//!
//! A link belongs to the domain it was created in. It goes away with the
//! program's handle unless it was made persistent, in which case it stays,
//! down, until another program attaches to it.

use alloc::{
    collections::VecDeque,
    format,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::device::network::{DevicePacket, MacAddress};
use crate::network::ipv4::Ipv4Address;
use crate::network::{InterfaceStats, NetworkInterface, NetworkManager};
use crate::sync::{IrqSpinLock, Mutex, Waker};

/// Locally administered, unicast prefix for the MAC addresses of TAP links.
const MAC_PREFIX: [u8; 2] = [0x02, 0x54];
/// Frames that wait for the program. Further ones are dropped.
const QUEUE_LIMIT: usize = 512;
const ETHERNET_HEADER: usize = 14;
/// The longest frame: the MTU, with a VLAN tag.
const FRAME_MAX: usize = 1500 + ETHERNET_HEADER + 4;
const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_IPV6: u16 = 0x86dd;
const PROTOCOL_TCP: u8 = 6;

static NEXT_MAC: AtomicU32 = AtomicU32::new(1);

/// Links that exist. Creating one, attaching to one and removing one happen
/// under this lock.
static LINKS: Mutex<Vec<Weak<TapInterface>>> = Mutex::new(Vec::new());

/// Links whose program is gone, waiting to leave their domain.
static CLOSED: IrqSpinLock<VecDeque<Arc<TapInterface>>> = IrqSpinLock::new(VecDeque::new());

/// Why a program cannot attach to a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachError {
    /// The name is malformed.
    InvalidName,
    /// The name belongs to a link that is not a TAP link.
    NotTap,
    /// Another program is attached to the link.
    Busy,
}

/// The network's end of a TAP link.
pub struct TapInterface {
    name: Arc<str>,
    mac: MacAddress,
    ip_address: IrqSpinLock<Option<Ipv4Address>>,
    /// Domain the link is registered in.
    owner: Weak<NetworkManager>,
    attached: AtomicBool,
    persistent: AtomicBool,
    frames: IrqSpinLock<VecDeque<DevicePacket>>,
    readable: Waker,
    stats: IrqSpinLock<InterfaceStats>,
}

impl TapInterface {
    fn new(name: &str, owner: &Arc<NetworkManager>) -> Self {
        let id = NEXT_MAC.fetch_add(1, Ordering::Relaxed).to_be_bytes();
        Self {
            name: Arc::from(name),
            mac: MacAddress::new([MAC_PREFIX[0], MAC_PREFIX[1], id[0], id[1], id[2], id[3]]),
            ip_address: IrqSpinLock::new(None),
            owner: Arc::downgrade(owner),
            attached: AtomicBool::new(true),
            persistent: AtomicBool::new(false),
            frames: IrqSpinLock::new(VecDeque::new()),
            readable: Waker::new_interruptible("tap"),
            stats: IrqSpinLock::new(InterfaceStats::default()),
        }
    }

    /// Remove the link from its domain, unless the name now belongs to another.
    fn unregister(&self) {
        let Some(network) = self.owner.upgrade() else {
            return;
        };
        let registered = network.get_interface(&self.name).is_some_and(|interface| {
            core::ptr::addr_eq(Arc::as_ptr(&interface), self as *const TapInterface)
        });
        if registered {
            network.unregister_interface(&self.name);
        }
    }
}

/// Remove the links whose programs are gone. Runs in the ingress worker.
pub(crate) fn retire_closed() {
    if CLOSED.lock().is_empty() {
        return;
    }
    retire_closed_locked(&mut LINKS.lock());
}

fn retire_closed_locked(links: &mut Vec<Weak<TapInterface>>) {
    loop {
        let Some(link) = CLOSED.lock().pop_front() else {
            break;
        };
        link.unregister();
    }
    links.retain(|link| link.strong_count() != 0);
}

/// The program's end of a TAP link.
pub struct TapHandle {
    link: Arc<TapInterface>,
}

/// Attach to the TAP link `requested` of `network`, and create it if there is
/// none.
///
/// # Arguments
///
/// * `network` - Domain of the link.
/// * `requested` - Name of the link. An empty one stands for `tap%d`, and `%d`
///   at the end of a name for the lowest number that makes it unused.
///
/// # Returns
///
/// The program's end. The link is up until it is dropped.
pub fn attach(network: &Arc<NetworkManager>, requested: &str) -> Result<TapHandle, AttachError> {
    // Removes the link later, and may have to before anything was received.
    crate::network::receive::ensure_rx_worker_started();

    let mut links = LINKS.lock();
    // A link that was just closed must not keep its name.
    retire_closed_locked(&mut links);

    let requested = if requested.is_empty() {
        "tap%d"
    } else {
        requested
    };
    let name = match requested.strip_suffix("%d") {
        Some(prefix) => (0u32..)
            .map(|number| format!("{prefix}{number}"))
            .find(|name| network.get_interface(name).is_none())
            .ok_or(AttachError::InvalidName)?,
        None => requested.to_string(),
    };
    if name.contains(['%', '/']) || name.contains(char::is_whitespace) {
        return Err(AttachError::InvalidName);
    }

    if network.get_interface(&name).is_some() {
        let link = links
            .iter()
            .filter_map(Weak::upgrade)
            .find(|link| *link.name == *name && link.owner.as_ptr() == Arc::as_ptr(network))
            .ok_or(AttachError::NotTap)?;
        // One that is not persistent is about to be removed.
        if !link.persistent.load(Ordering::Acquire) || link.attached.swap(true, Ordering::AcqRel) {
            return Err(AttachError::Busy);
        }
        return Ok(TapHandle { link });
    }

    let link = Arc::new(TapInterface::new(&name, network));
    let interface: Arc<dyn NetworkInterface> = link.clone();
    network
        .register_interface(&name, interface.clone())
        .map_err(|_| AttachError::InvalidName)?;
    if let Some(layer) = network.get_layer("ethernet")
        && let Some(ethernet) = layer
            .as_any()
            .downcast_ref::<crate::network::ethernet::EthernetLayer>()
    {
        ethernet.register_interface(&name, link.mac, interface);
    }
    links.push(Arc::downgrade(&link));
    Ok(TapHandle { link })
}

impl TapHandle {
    /// The name of the link.
    pub fn name(&self) -> &str {
        &self.link.name
    }

    /// Whether the link stays when this end is dropped.
    pub fn is_persistent(&self) -> bool {
        self.link.persistent.load(Ordering::Acquire)
    }

    /// Choose whether the link stays when this end is dropped.
    pub fn set_persistent(&self, persistent: bool) {
        self.link.persistent.store(persistent, Ordering::Release);
    }

    /// Whether a frame waits.
    pub fn has_frame(&self) -> bool {
        !self.link.frames.lock().is_empty()
    }

    /// The oldest frame that the network has sent and nobody has taken.
    pub fn take_frame(&self) -> Option<DevicePacket> {
        self.link.frames.lock().pop_front()
    }

    /// Woken when a frame arrives.
    pub fn readable(&self) -> &Waker {
        &self.link.readable
    }

    /// Have the network receive `frame`, after doing what `offload` asks for.
    ///
    /// # Returns
    ///
    /// `Ok(())` also if the network is too busy to take the frame, as on any
    /// link; an error if the frame is malformed.
    pub fn submit_frame(&self, frame: &[u8], offload: &Offload) -> Result<(), &'static str> {
        let frames = offload.apply(frame)?;
        let count = frames.len();
        let network = self.link.owner.upgrade().ok_or("tap: network removed")?;
        let accepted = crate::network::receive::enqueue_rx_packets_in(
            &network,
            self.link.name.clone(),
            frames.into_iter().map(DevicePacket::with_data).collect(),
        );
        self.link.stats.lock().drops += (count - accepted) as u64;
        Ok(())
    }
}

impl Drop for TapHandle {
    fn drop(&mut self) {
        self.link.attached.store(false, Ordering::Release);
        // Frames of one program are none of the next one's business.
        let frames = core::mem::take(&mut *self.link.frames.lock());
        drop(frames);
        // Removing the link takes its domain's locks, so leave it to the ingress
        // worker instead of whatever context closed the last handle.
        if !self.is_persistent() {
            CLOSED.lock().push_back(self.link.clone());
            crate::network::receive::wake_rx_worker();
        }
    }
}

impl NetworkInterface for TapInterface {
    fn name(&self) -> &str {
        &self.name
    }

    fn mac_address(&self) -> MacAddress {
        self.mac
    }

    fn link_kind(&self) -> u8 {
        scarlet_abi::network::LINK_KIND_TAP
    }

    fn link_state(&self) -> u8 {
        if self.attached.load(Ordering::Acquire) {
            scarlet_abi::network::LINK_UP
        } else {
            scarlet_abi::network::LINK_DOWN
        }
    }

    fn receive_packet(&self, packet: &DevicePacket) {
        // Deliver into the link's own domain, not the root network.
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

    fn send(&self, packet: DevicePacket) -> Result<(), &'static str> {
        let len = packet.len as u64;
        let queued = {
            let mut frames = self.frames.lock();
            // Looked at under the lock, so that closing leaves no frame behind.
            let room = self.attached.load(Ordering::Acquire) && frames.len() < QUEUE_LIMIT;
            if room {
                frames.push_back(packet);
            }
            room
        };
        {
            let mut stats = self.stats.lock();
            if queued {
                stats.tx_packets += 1;
                stats.tx_bytes += len;
            } else {
                stats.drops += 1;
            }
        }
        if queued {
            self.readable.wake_all();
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

/// What a program leaves to the kernel for a frame that it writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Offload {
    /// Start of the bytes to sum, and the place of the checksum in them.
    checksum: Option<(usize, usize)>,
    /// The TCP payload of each frame that the segment is split into.
    segment: Option<usize>,
}

impl Offload {
    const NEEDS_CHECKSUM: u8 = 1;
    const GSO_NONE: u8 = 0;
    const GSO_TCPV4: u8 = 1;
    const GSO_TCPV6: u8 = 4;
    const GSO_ECN: u8 = 0x80;

    /// Read a little-endian `struct virtio_net_hdr`.
    pub fn from_virtio_header(header: &[u8]) -> Result<Self, &'static str> {
        let header: &[u8; scarlet_abi::network::TAP_HEADER_MIN] =
            header.first_chunk().ok_or("tap: short header")?;
        let half = |at: usize| usize::from(u16::from_le_bytes([header[at], header[at + 1]]));
        let checksum = (header[0] & Self::NEEDS_CHECKSUM != 0).then(|| (half(6), half(8)));
        let segment = match header[1] & !Self::GSO_ECN {
            Self::GSO_NONE => None,
            Self::GSO_TCPV4 | Self::GSO_TCPV6 if half(4) != 0 && checksum.is_some() => {
                Some(half(4))
            }
            _ => return Err("tap: unsupported segmentation"),
        };
        Ok(Self { checksum, segment })
    }

    /// The complete frames to transmit for `frame`.
    fn apply(&self, frame: &[u8]) -> Result<Vec<Vec<u8>>, &'static str> {
        if frame.len() < ETHERNET_HEADER {
            return Err("tap: short frame");
        }
        if let (Some(size), Some((tcp, _))) = (self.segment, self.checksum) {
            return split_tcp(frame, tcp, size);
        }
        if frame.len() > FRAME_MAX {
            return Err("tap: frame exceeds the MTU");
        }
        let mut frame = frame.to_vec();
        if let Some((start, offset)) = self.checksum {
            let covered = frame.get_mut(start..).ok_or("tap: bad checksum offset")?;
            // The field holds the sum of the pseudo-header.
            let value = match checksum(0, covered) {
                0 => 0xffff,
                value => value,
            };
            covered
                .get_mut(offset..offset + 2)
                .ok_or("tap: bad checksum offset")?
                .copy_from_slice(&value.to_be_bytes());
        }
        Ok(vec![frame])
    }
}

/// Internet checksum of `bytes` and what `sum` already adds up.
fn checksum(mut sum: u32, bytes: &[u8]) -> u16 {
    sum += partial_sum(bytes);
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Sum of the big-endian halfwords of `bytes`, less than 2^17.
fn partial_sum(bytes: &[u8]) -> u32 {
    let mut sum = 0u64;
    for word in bytes.chunks(2) {
        sum += u64::from(u16::from_be_bytes([word[0], *word.get(1).unwrap_or(&0)]));
    }
    while sum >> 17 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u32
}

/// Split the TCP segment in `frame` into frames with at most `size` bytes of
/// payload. The TCP header is at `tcp`.
fn split_tcp(frame: &[u8], tcp: usize, size: usize) -> Result<Vec<Vec<u8>>, &'static str> {
    const MALFORMED: &str = "tap: malformed TCP segment";
    const FIN: u8 = 0x01;
    const PSH: u8 = 0x08;
    const CWR: u8 = 0x80;
    const IP: usize = ETHERNET_HEADER;

    let ipv4 = match u16::from_be_bytes([frame[12], frame[13]]) {
        ETHERTYPE_IPV4 => true,
        ETHERTYPE_IPV6 => false,
        _ => return Err(MALFORMED),
    };
    let ip_header = if ipv4 { 20 } else { 40 };
    if tcp < IP + ip_header || frame.len() < tcp + 20 {
        return Err(MALFORMED);
    }
    if ipv4 && usize::from(frame[IP] & 0xf) * 4 != tcp - IP {
        return Err(MALFORMED);
    }
    let payload_at = tcp + usize::from(frame[tcp + 12] >> 4) * 4;
    if payload_at < tcp + 20 || payload_at > frame.len() || payload_at + size > FRAME_MAX {
        return Err(MALFORMED);
    }
    let (headers, payload) = frame.split_at(payload_at);
    let sequence = u32::from_be_bytes(headers[tcp + 4..tcp + 8].try_into().unwrap());
    let identification = u16::from_be_bytes([headers[IP + 4], headers[IP + 5]]);
    let addresses = if ipv4 {
        IP + 12..IP + 20
    } else {
        IP + 8..IP + 40
    };
    let addresses = partial_sum(&headers[addresses]);

    let count = payload.len().div_ceil(size).max(1);
    let mut frames = Vec::with_capacity(count);
    for index in 0..count {
        let offset = index * size;
        let part = &payload[offset..payload.len().min(offset + size)];
        let mut frame = Vec::with_capacity(headers.len() + part.len());
        frame.extend_from_slice(headers);
        frame.extend_from_slice(part);

        let ip_length = (frame.len() - IP) as u16;
        if ipv4 {
            frame[IP + 2..IP + 4].copy_from_slice(&ip_length.to_be_bytes());
            let identification = identification.wrapping_add(index as u16);
            frame[IP + 4..IP + 6].copy_from_slice(&identification.to_be_bytes());
            frame[IP + 10..IP + 12].fill(0);
            let value = checksum(0, &frame[IP..tcp]);
            frame[IP + 10..IP + 12].copy_from_slice(&value.to_be_bytes());
        } else {
            frame[IP + 4..IP + 6].copy_from_slice(&(ip_length - 40).to_be_bytes());
        }

        let sequence = sequence.wrapping_add(offset as u32);
        frame[tcp + 4..tcp + 8].copy_from_slice(&sequence.to_be_bytes());
        if index != 0 {
            frame[tcp + 13] &= !CWR;
        }
        if index + 1 != count {
            frame[tcp + 13] &= !(FIN | PSH);
        }
        frame[tcp + 16..tcp + 18].fill(0);
        let tcp_length = (frame.len() - tcp) as u32;
        let pseudo_header = addresses + u32::from(PROTOCOL_TCP) + tcp_length;
        let value = checksum(pseudo_header, &frame[tcp..]);
        frame[tcp + 16..tcp + 18].copy_from_slice(&value.to_be_bytes());
        frames.push(frame);
    }
    Ok(frames)
}

/// The name of a link as a NUL-padded field, cut to fit.
pub fn name_field<const N: usize>(name: &str) -> [u8; N] {
    let mut field = [0; N];
    let length = name.len().min(N - 1);
    field[..length].copy_from_slice(&name.as_bytes()[..length]);
    field
}

/// The name in a NUL-padded field.
pub fn field_name(field: &[u8]) -> Option<String> {
    let end = field.iter().position(|byte| *byte == 0)?;
    core::str::from_utf8(&field[..end]).ok().map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::socket::{Inet4SocketAddress, SocketAddress, SocketControl, SocketObject};
    use crate::object::capability::Selectable;

    fn drain_ingress() {
        while crate::network::receive::drain_queued_rx_packets(64) > 0 {}
    }

    fn verify_tcp(frame: &[u8], ipv4: bool) {
        let tcp = if ipv4 { 34 } else { 54 };
        let addresses = if ipv4 { 26..34 } else { 22..54 };
        if ipv4 {
            assert_eq!(checksum(0, &frame[14..34]), 0);
        }
        let pseudo = partial_sum(&frame[addresses]) + 6 + (frame.len() - tcp) as u32;
        assert_eq!(checksum(pseudo, &frame[tcp..]), 0);
    }

    fn tcp_segment(ipv4: bool, payload: usize) -> (Vec<u8>, Offload) {
        let tcp = if ipv4 { 34 } else { 54 };
        let mut frame = vec![0u8; tcp + 20 + payload];
        if ipv4 {
            frame[12..14].copy_from_slice(&[0x08, 0x00]);
            frame[14] = 0x45;
            frame[18..20].copy_from_slice(&0xffffu16.to_be_bytes());
            frame[23] = 6;
            frame[26..34].copy_from_slice(&[10, 0, 0, 1, 10, 0, 0, 2]);
        } else {
            frame[12..14].copy_from_slice(&[0x86, 0xdd]);
            frame[14] = 0x60;
            frame[20] = 6;
            frame[22] = 0xfe;
            frame[38] = 0xfe;
            frame[53] = 1;
        }
        frame[tcp + 4..tcp + 8].copy_from_slice(&0xffff_ff00u32.to_be_bytes());
        frame[tcp + 12] = 0x50;
        frame[tcp + 13] = 0x80 | 0x10 | 0x08 | 0x01;
        for (index, byte) in frame[tcp + 20..].iter_mut().enumerate() {
            *byte = index as u8;
        }
        let mut header = [0u8; 10];
        header[0] = 1;
        header[1] = if ipv4 { 1 } else { 4 };
        header[4..6].copy_from_slice(&1000u16.to_le_bytes());
        header[6..8].copy_from_slice(&(tcp as u16).to_le_bytes());
        header[8..10].copy_from_slice(&16u16.to_le_bytes());
        (frame, Offload::from_virtio_header(&header).unwrap())
    }

    #[test_case]
    fn a_large_tcp_segment_is_split_into_valid_frames() {
        for ipv4 in [true, false] {
            let (segment, offload) = tcp_segment(ipv4, 2500);
            let tcp = if ipv4 { 34 } else { 54 };
            let frames = offload.apply(&segment).unwrap();
            assert_eq!(frames.len(), 3);
            let mut payload = Vec::new();
            for (index, frame) in frames.iter().enumerate() {
                verify_tcp(frame, ipv4);
                let sequence = u32::from_be_bytes(frame[tcp + 4..tcp + 8].try_into().unwrap());
                assert_eq!(sequence, 0xffff_ff00u32.wrapping_add(index as u32 * 1000));
                let flags = frame[tcp + 13];
                assert_eq!(flags & 0x80 != 0, index == 0);
                assert_eq!(flags & 0x09 == 0x09, index == 2);
                payload.extend_from_slice(&frame[tcp + 20..]);
            }
            assert_eq!(payload, segment[tcp + 20..]);
            if ipv4 {
                assert_eq!(frames[1][18..20], [0, 0]);
            }
        }
    }

    #[test_case]
    fn malformed_offload_requests_are_refused() {
        let (segment, offload) = tcp_segment(true, 2500);
        assert!(offload.apply(&segment[..40]).is_err());
        let mut wrong_header_length = segment.clone();
        wrong_header_length[14] = 0x46;
        assert!(offload.apply(&wrong_header_length).is_err());
        let mut long_tcp_header = segment[..60].to_vec();
        long_tcp_header[46] = 0xf0;
        assert!(offload.apply(&long_tcp_header).is_err());
        // Without segmentation the frame exceeds the MTU.
        assert!(Offload::default().apply(&segment).is_err());
        assert!(Offload::default().apply(&[0; 13]).is_err());

        let outside = Offload {
            checksum: Some((60, 16)),
            segment: None,
        };
        assert!(outside.apply(&[0; 60]).is_err());
        assert!(outside.apply(&[0; 77]).is_err());
        assert!(outside.apply(&[0; 78]).is_ok());
        // UDP fragmentation, a zero segment size, and TCP without a checksum.
        assert!(Offload::from_virtio_header(&[1, 3, 0, 0, 1, 0, 0, 0, 0, 0]).is_err());
        assert!(Offload::from_virtio_header(&[1, 1, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
        assert!(Offload::from_virtio_header(&[0, 1, 0, 0, 1, 0, 0, 0, 0, 0]).is_err());
        assert!(Offload::from_virtio_header(&[0; 9]).is_err());
    }

    #[test_case]
    fn a_program_exchanges_frames_with_the_network() {
        let network = NetworkManager::new_domain();
        let tap = attach(&network, "taptest0").unwrap();
        crate::network::config::configure_interface_ipv4(
            &network,
            "taptest0",
            Ipv4Address::new(10, 201, 0, 1),
            Ipv4Address::new(255, 255, 255, 0),
            None,
            100,
            true,
        )
        .unwrap();
        while tap.take_frame().is_some() {}

        // The network answers an ARP request of the guest.
        const GUEST: [u8; 6] = [0x02, 0, 0, 0, 0, 9];
        let mut request = vec![0xff; 6];
        request.extend_from_slice(&GUEST);
        request.extend_from_slice(&[0x08, 0x06, 0, 1, 0x08, 0, 6, 4, 0, 1]);
        request.extend_from_slice(&GUEST);
        request.extend_from_slice(&[10, 201, 0, 2]);
        request.extend_from_slice(&[0; 6]);
        request.extend_from_slice(&[10, 201, 0, 1]);
        tap.submit_frame(&request, &Offload::default()).unwrap();
        assert!(!tap.has_frame());
        drain_ingress();
        let reply = tap.take_frame().unwrap();
        assert_eq!(reply.as_slice()[..6], GUEST);
        assert_eq!(reply.as_slice()[20..22], [0, 2]);
        assert_eq!(reply.as_slice()[28..32], [10, 201, 0, 1]);

        // A datagram for the guest arrives as a frame, with its address known.
        let layer = network.get_layer("udp").unwrap();
        let socket = layer
            .as_any()
            .downcast_ref::<crate::network::udp::UdpLayer>()
            .unwrap()
            .create_socket();
        socket.set_nonblocking(true);
        SocketControl::bind(
            socket.as_ref(),
            &SocketAddress::Inet(Inet4SocketAddress::new([0; 4], 5300)),
        )
        .unwrap();
        let guest = SocketAddress::Inet(Inet4SocketAddress::new([10, 201, 0, 2], 7));
        assert_eq!(socket.sendto(b"ping", &guest, 0), Ok(4));
        let frame = tap.take_frame().unwrap();
        assert_eq!(frame.as_slice()[..6], GUEST);
        assert_eq!(&frame.as_slice()[42..46], b"ping");

        // The guest's answer leaves the UDP checksum to the kernel.
        let mut answer = frame.as_slice()[..46].to_vec();
        answer.copy_within(0..6, 6);
        let mac = network.get_interface("taptest0").unwrap().mac_address();
        answer[..6].copy_from_slice(mac.as_bytes());
        let (source, destination) = (answer[26..30].to_vec(), answer[30..34].to_vec());
        answer[26..30].copy_from_slice(&destination);
        answer[30..34].copy_from_slice(&source);
        answer[34..38].copy_from_slice(&[0, 7, 0x14, 0xb4]);
        answer[42..46].copy_from_slice(b"pong");
        let pseudo_header = !checksum(partial_sum(&answer[26..34]) + 17 + 12, &[]);
        answer[40..42].copy_from_slice(&pseudo_header.to_be_bytes());
        let offload = Offload {
            checksum: Some((34, 6)),
            segment: None,
        };
        tap.submit_frame(&answer, &offload).unwrap();
        drain_ingress();
        let mut buffer = [0u8; 16];
        let (count, _) = socket.recvfrom(&mut buffer, 0).unwrap();
        assert_eq!(&buffer[..count], b"pong");
    }

    #[test_case]
    fn a_link_lives_as_long_as_its_program_unless_persistent() {
        let network = NetworkManager::new_domain();
        let first = attach(&network, "").unwrap();
        let second = attach(&network, "vm%d").unwrap();
        assert_eq!((first.name(), second.name()), ("tap0", "vm0"));
        assert_eq!(attach(&network, "tap0").err(), Some(AttachError::Busy));
        assert_eq!(
            attach(&network, "a b").err(),
            Some(AttachError::InvalidName)
        );
        // The same name in another domain is another link.
        let other = NetworkManager::new_domain();
        assert_eq!(attach(&other, "tap0").unwrap().name(), "tap0");

        // The name is free at once, before the worker ran.
        drop(first);
        let first = attach(&network, "tap0").unwrap();
        drop(first);
        drain_ingress();
        assert!(network.get_interface("tap0").is_none());

        second.set_persistent(true);
        drop(second);
        drain_ingress();
        let link = network.get_interface("vm0").unwrap();
        assert_eq!(link.link_state(), scarlet_abi::network::LINK_DOWN);
        link.send(DevicePacket::with_data(vec![0; 60])).unwrap();
        let second = attach(&network, "vm0").unwrap();
        assert_eq!(link.link_state(), scarlet_abi::network::LINK_UP);
        assert!(second.is_persistent() && !second.has_frame());
        second.set_persistent(false);
        drop(second);
        drain_ingress();
        assert!(network.get_interface("vm0").is_none());
    }

    #[test_case]
    fn a_link_of_another_kind_cannot_be_attached_to() {
        let outer = NetworkManager::new_domain();
        let inner = NetworkManager::new_domain();
        let _pair = crate::network::veth::create_pair(&outer, "vethtap0", &inner, "eth0").unwrap();
        assert_eq!(attach(&outer, "vethtap0").err(), Some(AttachError::NotTap));
    }
}
