//! TCP protocol layer
//!
//! This module implements the TCP 3-way handshake, window scaling,
//! flow control, and retransmission.

#[cfg(test)]
mod flow_tests;
mod timing;
use crate::network::profile as net_profile;
use timing::RetransmissionTiming;

use crate::sync::counter::SaturatingCounter;
use crate::sync::{IrqRwSpinLock, IrqSpinLock, Lazy, SpinLock, WaitResult};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicUsize, Ordering};

use crate::network::ipv4::Ipv4Address;
use crate::network::protocol_stack::{LayerContext, NetworkLayer, NetworkLayerStats};
use crate::network::socket::SocketError;
use crate::network::socket::{
    Inet4SocketAddress, SocketAddress, SocketControl, SocketObject, SocketState,
};
use crate::sched::scheduler::current_task_id;

/// Copy and consume a prefix without moving the unread deque contents.
fn drain_recv_buffer(recv_buf: &mut VecDeque<u8>, buffer: &mut [u8], len: usize) {
    let (first, second) = recv_buf.as_slices();
    let first_len = len.min(first.len());
    buffer[..first_len].copy_from_slice(&first[..first_len]);
    buffer[first_len..len].copy_from_slice(&second[..len - first_len]);
    drop(recv_buf.drain(..len));
}

/// TCP connection states
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TcpState {
    Closed,
    Listen,
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
}

const fn tcp_receive_side_open(state: TcpState) -> bool {
    matches!(
        state,
        TcpState::Established | TcpState::FinWait1 | TcpState::FinWait2
    )
}

const fn tcp_receive_side_eof(state: TcpState) -> bool {
    matches!(
        state,
        TcpState::CloseWait
            | TcpState::Closing
            | TcpState::LastAck
            | TcpState::TimeWait
            | TcpState::Closed
    )
}

const fn tcp_send_side_open(state: TcpState) -> bool {
    matches!(state, TcpState::Established | TcpState::CloseWait)
}

const fn tcp_connection_present(state: TcpState) -> bool {
    matches!(
        state,
        TcpState::Established
            | TcpState::FinWait1
            | TcpState::FinWait2
            | TcpState::CloseWait
            | TcpState::Closing
            | TcpState::LastAck
    )
}

const fn state_after_peer_fin(state: TcpState, local_fin_acknowledged: bool) -> TcpState {
    match state {
        TcpState::Established => TcpState::CloseWait,
        TcpState::FinWait1 if local_fin_acknowledged => TcpState::TimeWait,
        TcpState::FinWait1 => TcpState::Closing,
        TcpState::FinWait2 => TcpState::TimeWait,
        _ => state,
    }
}

/// TCP flags
pub mod tcp_flags {
    pub const FIN: u8 = 0x01;
    pub const SYN: u8 = 0x02;
    pub const RST: u8 = 0x04;
    pub const PSH: u8 = 0x08;
    pub const ACK: u8 = 0x10;
    pub const URG: u8 = 0x20;
}

/// Buffer size limits (prevent memory exhaustion)
const MAX_SEND_BUFFER_SIZE: usize = 1024 * 1024; // Allocated on demand, at most 1 MiB
const MAX_RECV_BUFFER_SIZE: usize = 1024 * 1024; // Allocated on demand, at most 1 MiB per socket
const TCP_LOCAL_WINDOW_SHIFT: u8 = 4;
const MAX_UNACKED_SEGMENTS: usize = 1024; // Enough for a full 1 MiB scaled window
const IPV4_HEADER_SIZE: usize = 20;
const TCP_HEADER_SIZE: usize = 20;
const TCP_LOCAL_MSS: usize =
    crate::network::ethernet::ETHERNET_MTU - IPV4_HEADER_SIZE - TCP_HEADER_SIZE;
const TCP_IPV4_DEFAULT_MSS: u16 = 536;
const TCP_OPTION_END: u8 = 0;
const TCP_OPTION_NOP: u8 = 1;
const TCP_OPTION_MSS: u8 = 2;
const TCP_OPTION_MSS_LENGTH: u8 = 4;
const TCP_OPTION_WINDOW_SCALE: u8 = 3;
const WINDOW_UPDATE_THRESHOLD: u16 = 8192;
const LOG_TCP_HTTPS: bool = false;
const MAX_SOCKET_TIMEOUT_MS: usize = i32::MAX as usize;

/// Send one ACK/reader wake per this many segments while a driver RX worker
/// drains its bounded packet batch. A single segment still gets an immediate
/// ACK because the batch ends as soon as the hardware queue is empty.
pub(crate) const RX_NOTIFY_BATCH_SIZE: usize = 32;

/// Retire outbound data from one cumulative ACK per this many segments. This
/// runs more often than receive notification so a streaming writer can refill
/// its send buffer without waiting for a full receive-notification interval.
pub(crate) const TX_ACK_INPUT_BATCH_SIZE: usize = 8;

static RX_BATCH_DEPTH: AtomicUsize = AtomicUsize::new(0);
static DEFERRED_RX_SOCKETS: Lazy<IrqSpinLock<Vec<Weak<TcpSocket>>>> =
    Lazy::new(|| IrqSpinLock::new(Vec::new()));
static DEFERRED_ACK_SOCKETS: Lazy<IrqSpinLock<Vec<Weak<TcpSocket>>>> =
    Lazy::new(|| IrqSpinLock::new(Vec::new()));

static TX_READY_SEQUENCE: AtomicUsize = AtomicUsize::new(0);
static TX_WAITERS_PENDING: AtomicBool = AtomicBool::new(false);
static TX_WAITERS: Lazy<IrqSpinLock<Vec<Weak<TcpSocket>>>> =
    Lazy::new(|| IrqSpinLock::new(Vec::new()));

/// Called after a full transport queue gains capacity, or is retired. Wake
/// only sockets that actually encountered local admission backpressure.
pub fn notify_transmit_available() {
    TX_READY_SEQUENCE.fetch_add(1, Ordering::Release);
    if !TX_WAITERS_PENDING.load(Ordering::Acquire) {
        return;
    }
    let waiters = {
        let mut list = TX_WAITERS.lock();
        TX_WAITERS_PENDING.store(false, Ordering::Release);
        core::mem::take(&mut *list)
    };
    for socket in waiters.into_iter().filter_map(|weak| weak.upgrade()) {
        socket.driver_tx_blocked.store(false, Ordering::Release);
        socket.notify_write_waiters_now();
    }
}

fn flush_notification_sockets(sockets: Vec<Weak<TcpSocket>>) {
    for socket in sockets {
        if let Some(socket) = socket.upgrade() {
            socket.flush_deferred_rx();
        }
    }
}

fn flush_ack_sockets(sockets: Vec<Arc<TcpSocket>>) {
    for socket in sockets {
        socket.flush_deferred_ack_input();
    }
}

/// Detach the current registration set. Clearing each socket's registration
/// bit while the list is still locked ensures a concurrent producer either
/// joins this set or queues itself for the next one.
fn take_deferred_sockets() -> Vec<Weak<TcpSocket>> {
    let mut deferred = DEFERRED_RX_SOCKETS.lock();
    let sockets = core::mem::take(&mut *deferred);
    for socket in &sockets {
        if let Some(socket) = socket.upgrade() {
            socket
                .deferred_notify_registered
                .store(false, Ordering::SeqCst);
        }
    }
    sockets
}

fn take_deferred_ack_sockets() -> Vec<Arc<TcpSocket>> {
    let mut deferred = DEFERRED_ACK_SOCKETS.lock();
    let sockets: Vec<_> = core::mem::take(&mut *deferred)
        .into_iter()
        .filter_map(|socket| socket.upgrade())
        .collect();
    for socket in &sockets {
        socket
            .ack_deferred_registered
            .store(false, Ordering::SeqCst);
    }
    sockets
}

/// Start deferring receive notifications for one bounded driver RX batch.
pub(crate) fn begin_rx_batch() {
    RX_BATCH_DEPTH.fetch_add(1, Ordering::SeqCst);
}

/// Deliver the ACK/wakeups accumulated so far without ending the batch.
pub(crate) fn flush_rx_batch() {
    flush_notification_sockets(take_deferred_sockets());
}

/// Retire cumulative outbound acknowledgements accumulated so far.
pub(crate) fn flush_ack_input() {
    flush_ack_sockets(take_deferred_ack_sockets());
}

/// End a driver RX batch. Notifications arriving after the last flush are
/// drained under the same lock that disables deferral, so none can be lost.
pub(crate) fn end_rx_batch() {
    let acks = {
        let mut deferred = DEFERRED_ACK_SOCKETS.lock();
        RX_BATCH_DEPTH.fetch_sub(1, Ordering::SeqCst);
        let sockets: Vec<_> = core::mem::take(&mut *deferred)
            .into_iter()
            .filter_map(|socket| socket.upgrade())
            .collect();
        for socket in &sockets {
            socket
                .ack_deferred_registered
                .store(false, Ordering::SeqCst);
        }
        sockets
    };
    let notifications = {
        let mut deferred = DEFERRED_RX_SOCKETS.lock();
        let sockets = core::mem::take(&mut *deferred);
        for socket in &sockets {
            if let Some(socket) = socket.upgrade() {
                socket
                    .deferred_notify_registered
                    .store(false, Ordering::SeqCst);
            }
        }
        sockets
    };
    flush_ack_sockets(acks);
    flush_notification_sockets(notifications);
}

fn receive_window_update_needed(advertised_edge: Option<u32>, ack: u32, window: u32) -> bool {
    let Some(previous) = advertised_edge else {
        return false;
    };
    let edge = ack.wrapping_add(window);
    if !seq_after(edge, previous) {
        return false;
    }
    // Compare with the window on the wire, not the last local drain. Otherwise
    // many sub-threshold reads silently reopen the window and the sender must
    // wait for a persist probe. Reopen a zero/sub-MSS window promptly as well.
    edge.wrapping_sub(previous) >= WINDOW_UPDATE_THRESHOLD as u32
        || seq_before_or_equal(previous, ack)
        || (previous.wrapping_sub(ack) < TCP_LOCAL_MSS as u32 && window as usize >= TCP_LOCAL_MSS)
}

/// TCP header
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct TcpHeader {
    /// Source port
    pub src_port: u16,
    /// Destination port
    pub dst_port: u16,
    /// Sequence number
    pub seq_number: u32,
    /// Acknowledgment number
    pub ack_number: u32,
    /// Data offset (4 bits) + reserved (4 bits) + flags (8 bits)
    pub data_offset_flags: u16,
    /// Window size
    pub window_size: u16,
    /// Checksum
    pub checksum: u16,
    /// Urgent pointer
    pub urgent_pointer: u16,
}

impl TcpHeader {
    /// Create a new TCP header
    pub fn new(src_port: u16, dst_port: u16) -> Self {
        Self {
            src_port,
            dst_port,
            seq_number: 0,
            ack_number: 0,
            data_offset_flags: 0x5000, // Data offset = 5 (20 bytes), no flags
            window_size: 65535,
            checksum: 0,
            urgent_pointer: 0,
        }
    }

    /// Get TCP flags
    pub fn flags(&self) -> u8 {
        (self.data_offset_flags & 0x3F) as u8
    }

    /// Set TCP flags
    pub fn set_flags(&mut self, flags: u8) {
        self.data_offset_flags = (self.data_offset_flags & 0xFFC0) | (flags as u16 & 0x3F);
    }

    /// Get data offset in bytes
    pub fn data_offset(&self) -> usize {
        ((self.data_offset_flags >> 12) as usize) * 4
    }

    fn set_data_offset(&mut self, header_length: usize) {
        debug_assert!(header_length >= TCP_HEADER_SIZE);
        debug_assert!(header_length.is_multiple_of(4));
        debug_assert!(header_length / 4 <= 0x0f);
        self.data_offset_flags =
            (self.data_offset_flags & 0x0fff) | (((header_length / 4) as u16) << 12);
    }

    /// Calculate TCP checksum
    pub fn calculate_checksum(&self, src_ip: [u8; 4], dst_ip: [u8; 4], data: &[u8]) -> u16 {
        self.calculate_checksum_with_options(src_ip, dst_ip, &[], data)
    }

    fn calculate_checksum_with_options(
        &self,
        src_ip: [u8; 4],
        dst_ip: [u8; 4],
        options: &[u8],
        data: &[u8],
    ) -> u16 {
        let tcp_len = (TCP_HEADER_SIZE + options.len() + data.len()) as u16;
        let mut pseudo = [0u8; 12];
        pseudo[..4].copy_from_slice(&src_ip);
        pseudo[4..8].copy_from_slice(&dst_ip);
        pseudo[9] = 6;
        pseudo[10..].copy_from_slice(&tcp_len.to_be_bytes());
        let mut header = *self;
        header.checksum = 0;
        let bytes = header.to_array();
        // Carry an odd byte across slice boundaries: padding each slice would
        // change the wire checksum for an odd-sized options/data boundary.
        let mut sum = 0u32;
        let mut high = None;
        for mut slice in [pseudo.as_slice(), bytes.as_slice(), options, data] {
            if slice.is_empty() {
                continue;
            }
            if let Some(first) = high.take() {
                sum += u16::from_be_bytes([first, slice[0]]) as u32;
                sum = (sum & 0xffff) + (sum >> 16);
                slice = &slice[1..];
            }
            let mut pairs = slice.chunks_exact(2);
            for pair in &mut pairs {
                sum += u16::from_be_bytes([pair[0], pair[1]]) as u32;
                sum = (sum & 0xffff) + (sum >> 16);
            }
            high = pairs.remainder().first().copied();
        }
        if let Some(byte) = high {
            sum += (byte as u32) << 8;
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !sum as u16
    }

    /// Serialize header to bytes
    fn to_array(&self) -> [u8; 20] {
        let mut bytes = [0; 20];
        bytes[0..2].copy_from_slice(&self.src_port.to_be_bytes());
        bytes[2..4].copy_from_slice(&self.dst_port.to_be_bytes());
        bytes[4..8].copy_from_slice(&self.seq_number.to_be_bytes());
        bytes[8..12].copy_from_slice(&self.ack_number.to_be_bytes());
        bytes[12..14].copy_from_slice(&self.data_offset_flags.to_be_bytes());
        bytes[14..16].copy_from_slice(&self.window_size.to_be_bytes());
        bytes[16..18].copy_from_slice(&self.checksum.to_be_bytes());
        bytes[18..20].copy_from_slice(&self.urgent_pointer.to_be_bytes());
        bytes
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.to_array().to_vec()
    }

    /// Parse header from bytes
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 20 {
            return None;
        }

        Some(Self {
            src_port: u16::from_be_bytes([bytes[0], bytes[1]]),
            dst_port: u16::from_be_bytes([bytes[2], bytes[3]]),
            seq_number: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            ack_number: u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            data_offset_flags: u16::from_be_bytes([bytes[12], bytes[13]]),
            window_size: u16::from_be_bytes([bytes[14], bytes[15]]),
            checksum: u16::from_be_bytes([bytes[16], bytes[17]]),
            urgent_pointer: u16::from_be_bytes([bytes[18], bytes[19]]),
        })
    }
}

fn tcp_mss_option(mss: u16) -> [u8; TCP_OPTION_MSS_LENGTH as usize] {
    let [high, low] = mss.to_be_bytes();
    [TCP_OPTION_MSS, TCP_OPTION_MSS_LENGTH, high, low]
}

fn parse_tcp_mss_option(options: &[u8]) -> Option<u16> {
    let mut offset = 0usize;
    while offset < options.len() {
        match options[offset] {
            TCP_OPTION_END => return None,
            TCP_OPTION_NOP => {
                offset += 1;
            }
            kind => {
                let length = usize::from(*options.get(offset + 1)?);
                if length < 2 || offset + length > options.len() {
                    return None;
                }
                if kind == TCP_OPTION_MSS && length == usize::from(TCP_OPTION_MSS_LENGTH) {
                    let mss = u16::from_be_bytes([options[offset + 2], options[offset + 3]]);
                    return (mss != 0).then_some(mss);
                }
                offset += length;
            }
        }
    }
    None
}

// RFC 7323: negotiate only on SYN, including shift zero. Values above
// fourteen are clamped; malformed lengths must never become a shift operand.
fn parse_tcp_window_scale_option(options: &[u8]) -> Option<u8> {
    let mut offset = 0;
    while offset < options.len() {
        match options[offset] {
            TCP_OPTION_END => break,
            TCP_OPTION_NOP => offset += 1,
            kind => {
                let length = usize::from(*options.get(offset + 1)?);
                if length < 2 || offset + length > options.len() {
                    return None;
                }
                if kind == TCP_OPTION_WINDOW_SCALE && length == 3 {
                    return Some(options[offset + 2].min(14));
                }
                offset += length;
            }
        }
    }
    None
}

fn tcp_syn_options(scale: Option<u8>) -> ([u8; 8], usize) {
    let mut options = [0; 8];
    options[..4].copy_from_slice(&tcp_mss_option(TCP_LOCAL_MSS as u16));
    if let Some(scale) = scale {
        options[4..].copy_from_slice(&[TCP_OPTION_NOP, TCP_OPTION_WINDOW_SCALE, 3, scale]);
        (options, 8)
    } else {
        (options, 4)
    }
}

fn effective_tcp_mss(peer_mss: u16) -> usize {
    usize::from(peer_mss).clamp(1, TCP_LOCAL_MSS)
}

/// Unacknowledged TCP segment for retransmission tracking
#[derive(Clone)]
struct UnackedSegment {
    /// Sequence number of first byte
    seq: u32,
    /// Data to retransmit
    data: Vec<u8>,
    /// TCP options that must be repeated when retransmitting this segment.
    options: Vec<u8>,
    /// Flags (SYN, FIN, PSH, etc.)
    flags: u8,
    /// Transmission count
    tx_count: u16,
    /// Last transmission timestamp (ticks)
    last_tx_time: u64,
}

/// Out-of-order TCP segment for reassembly
#[derive(Clone)]
struct OutOfOrderSegment {
    /// Sequence number of first byte
    seq: u32,
    /// Segment data
    data: Vec<u8>,
    /// TCP flags carried by the segment
    flags: u8,
}

impl PartialEq for OutOfOrderSegment {
    fn eq(&self, other: &Self) -> bool {
        self.seq == other.seq
    }
}

impl Eq for OutOfOrderSegment {}

impl PartialOrd for OutOfOrderSegment {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        self.seq.partial_cmp(&other.seq)
    }
}

impl Ord for OutOfOrderSegment {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.seq.cmp(&other.seq)
    }
}

/// Retransmission timer handler
struct RetransTimer {
    socket: Weak<TcpSocket>,
    seq: u32,
}

impl crate::timer::TimerHandler for RetransTimer {
    fn on_timer_expired(self: Arc<Self>, _context: usize) {
        if let Some(socket) = self.socket.upgrade() {
            let handler: Arc<dyn crate::timer::TimerHandler> = self.clone();
            if socket.take_active_retrans_timer(&handler) {
                socket.handle_retrans_timeout(self.seq);
            }
        }
    }
}

struct ActiveRetransTimer {
    handle: crate::timer::TimerHandle,
    handler: Arc<dyn crate::timer::TimerHandler>,
}

struct PeerWindow {
    bytes: u32,
    update: Option<(u32, u32)>,
}

impl PeerWindow {
    const fn new() -> Self {
        Self {
            bytes: 65535,
            update: None,
        }
    }
    fn update(&mut self, seq: u32, ack: u32, bytes: u32) -> bool {
        if self.update.is_some_and(|(last_seq, last_ack)| {
            seq_before(seq, last_seq) || (seq == last_seq && seq_before(ack, last_ack))
        }) {
            return false;
        }
        let changed = self.bytes != bytes;
        self.bytes = bytes;
        self.update = Some((seq, ack));
        changed
    }
}

struct PersistTimer {
    socket: Weak<TcpSocket>,
}
impl crate::timer::TimerHandler for PersistTimer {
    fn on_timer_expired(self: Arc<Self>, _: usize) {
        if let Some(socket) = self.socket.upgrade() {
            let handler: Arc<dyn crate::timer::TimerHandler> = self.clone();
            let owns = {
                let mut active = socket.persist_timer.lock();
                if active
                    .as_ref()
                    .is_some_and(|timer| Arc::ptr_eq(&timer.handler, &handler))
                {
                    active.take();
                    true
                } else {
                    false
                }
            };
            if owns {
                socket.probe_zero_window();
            }
        }
    }
}

/// TCP socket (full implementation)
pub struct TcpSocket {
    /// Keeps the socket's network domain alive while the socket exists.
    _network: Option<Arc<crate::network::NetworkManager>>,

    /// TCP connection state
    state: IrqSpinLock<TcpState>,

    /// Local IP address
    local_ip: IrqSpinLock<Option<Ipv4Address>>,
    /// Local port
    pub(crate) local_port: AtomicU16,

    /// Remote IP address
    remote_ip: IrqSpinLock<Option<Ipv4Address>>,
    /// Remote port
    remote_port: AtomicU16,

    /// Sequence numbers
    send_seq: AtomicU32,
    send_unacked: AtomicU32,
    recv_seq: AtomicU32,
    recv_ack: AtomicU32,

    /// Window size
    peer_window: IrqSpinLock<PeerWindow>,
    recv_window: AtomicU32,
    peer_window_shift: AtomicU8,
    local_window_shift: AtomicU8,
    window_scaling: AtomicBool,
    /// Furthest receive-window edge actually offered to the peer. Reads may
    /// reopen the window in increments smaller than the notification threshold.
    advertised_recv_edge: IrqSpinLock<Option<u32>>,
    /// Maximum TCP payload accepted by the peer for this connection.
    peer_mss: AtomicU16,

    /// Data buffers
    send_buffer: IrqSpinLock<VecDeque<u8>>,
    recv_buffer: IrqSpinLock<VecDeque<u8>>,
    /// Serializes payload writes so sequence numbers and rollback stay ordered.
    // Serializes application writes, never acquired by ACK/RTO/IRQ paths.
    // Leave interrupts enabled while encoding an entire application buffer;
    // the individual shared socket/device structures retain their IRQ guards.
    transmit_lock: SpinLock<()>,
    driver_tx_blocked: AtomicBool,

    /// Reference to TCP layer
    tcp_layer: Weak<TcpLayer>,
    /// Weak self reference for registration
    self_weak: Weak<TcpSocket>,
    /// Pending accepted connections (listener only)
    pending_accept: IrqSpinLock<VecDeque<Arc<TcpSocket>>>,
    /// Half-open connections waiting for the final ACK (listener only).
    pending_syn: IrqSpinLock<VecDeque<Arc<TcpSocket>>>,
    /// Maximum backlog size (from listen())
    max_backlog: AtomicUsize,

    /// Statistics
    bytes_sent: SaturatingCounter,
    bytes_received: SaturatingCounter,

    /// RTT sampling, estimation and capability-selected timeout publication.
    timing: RetransmissionTiming,
    /// Retransmission count for exponential backoff.
    retrans_count: AtomicU16,
    /// Active retransmission timer and its strongly retained callback.
    retrans_timer: IrqSpinLock<Option<ActiveRetransTimer>>,
    persist_timer: IrqSpinLock<Option<ActiveRetransTimer>>,
    persist_delay_ms: AtomicU32,

    /// List of unacknowledged segments for retransmission
    unacked_segments: IrqSpinLock<VecDeque<UnackedSegment>>,

    /// Out-of-order segments for reassembly (sorted by sequence number)
    out_of_order: IrqSpinLock<BTreeMap<u32, OutOfOrderSegment>>,

    /// Waker for blocking accept() operations
    accept_waker: IrqSpinLock<Option<Arc<crate::sync::Waker>>>,
    /// Waker for blocking recv() operations
    recv_waker: IrqSpinLock<Option<Arc<crate::sync::Waker>>>,
    /// ACK and socket wake work deferred until the current driver RX batch ends.
    rx_notify_pending: AtomicBool,
    write_notify_pending: AtomicBool,
    ack_input_pending: AtomicBool,
    deferred_ack_header: IrqSpinLock<Option<TcpHeader>>,
    ack_deferred_registered: AtomicBool,
    deferred_notify_registered: AtomicBool,
    /// Waker for blocking send() operations
    send_waker: IrqSpinLock<Option<Arc<crate::sync::Waker>>>,
    /// Block mode: true for blocking, false for non-blocking
    blocking_mode: AtomicBool,
    /// Read timeout in milliseconds. Zero means no timeout.
    read_timeout_ms: AtomicU32,
    /// Write timeout in milliseconds. Zero means no timeout.
    write_timeout_ms: AtomicU32,
    /// Deferred asynchronous error consumed by `SO_ERROR`-style queries.
    pending_error: IrqSpinLock<Option<SocketError>>,
    /// Direct peer for in-kernel loopback connections.
    loopback_peer: IrqSpinLock<Weak<TcpSocket>>,
    /// Listening socket that should receive this socket once the handshake completes.
    accept_listener: IrqSpinLock<Weak<TcpSocket>>,
    /// Whether this socket has already been queued for accept().
    accept_queued: AtomicBool,

    /// Duplicate ACK count for Fast Retransmit
    dup_ack_count: AtomicU16,
    /// Last ACK sequence number for detecting duplicates
    last_ack_seq: AtomicU32,
}

impl TcpSocket {
    const INITIAL_RTO_NS: u64 = crate::timer::ms_to_ns(1_000);
    const MIN_RTO_NS: u64 = crate::timer::ms_to_ns(10);
    const MAX_RTO_NS: u64 = crate::timer::ms_to_ns(120_000);
    const MAX_SEGMENT_TRANSMISSIONS: u16 = 12;

    /// Safely downcast a SocketObject to TcpSocket using Any trait
    ///
    /// Returns None if socket is not a TcpSocket.
    /// This is completely safe and does not use any unsafe code.
    pub fn from_socket_object(socket: &dyn SocketObject) -> Option<&Self> {
        socket.as_any().downcast_ref::<TcpSocket>()
    }

    /// Blocking accept - waits for a connection
    pub fn accept_blocking(
        &self,
        task_id: usize,
        trapframe: &mut crate::arch::Trapframe,
    ) -> Result<Arc<dyn SocketObject>, SocketError> {
        if self.get_state() != TcpState::Listen {
            return Err(SocketError::NotListening);
        }

        let nonblocking = !self.blocking_mode.load(Ordering::SeqCst);

        loop {
            {
                let mut pending = self.pending_accept.lock();
                if let Some(socket) = pending.pop_front() {
                    return Ok(socket as Arc<dyn SocketObject>);
                }
            }

            if nonblocking {
                return Err(SocketError::WouldBlock);
            }

            let waker = {
                let mut waker_lock = self.accept_waker.lock();
                waker_lock
                    .get_or_insert_with(|| {
                        Arc::new(crate::sync::Waker::new_interruptible("tcp_accept"))
                    })
                    .clone()
            };

            {
                let mut pending = self.pending_accept.lock();
                if let Some(socket) = pending.pop_front() {
                    return Ok(socket as Arc<dyn SocketObject>);
                }
            }

            if waker.wait_result(task_id, trapframe) == WaitResult::Interrupted {
                return Err(SocketError::Interrupted);
            }
        }
    }

    /// Create a new TCP socket
    pub fn new(tcp_layer: Weak<TcpLayer>) -> Arc<Self> {
        let network = tcp_layer.upgrade().and_then(|layer| layer.network.get());
        Arc::new_cyclic(|weak| Self {
            _network: network,
            state: IrqSpinLock::new(TcpState::Closed),
            local_ip: IrqSpinLock::new(None),
            local_port: AtomicU16::new(0),
            remote_ip: IrqSpinLock::new(None),
            remote_port: AtomicU16::new(0),
            send_seq: AtomicU32::new(0),
            send_unacked: AtomicU32::new(0),
            recv_seq: AtomicU32::new(0),
            recv_ack: AtomicU32::new(0),
            peer_window: IrqSpinLock::new(PeerWindow::new()),
            recv_window: AtomicU32::new(MAX_RECV_BUFFER_SIZE as u32),
            peer_window_shift: AtomicU8::new(0),
            local_window_shift: AtomicU8::new(0),
            window_scaling: AtomicBool::new(false),
            advertised_recv_edge: IrqSpinLock::new(None),
            peer_mss: AtomicU16::new(TCP_IPV4_DEFAULT_MSS),
            send_buffer: IrqSpinLock::new(VecDeque::new()),
            recv_buffer: IrqSpinLock::new(VecDeque::new()),
            transmit_lock: SpinLock::new(()),
            driver_tx_blocked: AtomicBool::new(false),
            tcp_layer,
            self_weak: weak.clone(),
            pending_accept: IrqSpinLock::new(VecDeque::new()),
            pending_syn: IrqSpinLock::new(VecDeque::new()),
            max_backlog: AtomicUsize::new(0),
            bytes_sent: SaturatingCounter::new(0),
            bytes_received: SaturatingCounter::new(0),

            timing: RetransmissionTiming::new(),
            retrans_count: AtomicU16::new(0),
            retrans_timer: IrqSpinLock::new(None),
            persist_timer: IrqSpinLock::new(None),
            persist_delay_ms: AtomicU32::new(0),

            // Unacked segments list
            unacked_segments: IrqSpinLock::new(VecDeque::new()),

            // Out-of-order segments map
            out_of_order: IrqSpinLock::new(BTreeMap::new()),

            // Blocking support
            accept_waker: IrqSpinLock::new(None),
            recv_waker: IrqSpinLock::new(None),
            rx_notify_pending: AtomicBool::new(false),
            write_notify_pending: AtomicBool::new(false),
            ack_input_pending: AtomicBool::new(false),
            deferred_ack_header: IrqSpinLock::new(None),
            ack_deferred_registered: AtomicBool::new(false),
            deferred_notify_registered: AtomicBool::new(false),
            send_waker: IrqSpinLock::new(None),
            blocking_mode: AtomicBool::new(true), // Default to blocking mode
            read_timeout_ms: AtomicU32::new(0),
            write_timeout_ms: AtomicU32::new(0),
            pending_error: IrqSpinLock::new(None),
            loopback_peer: IrqSpinLock::new(Weak::new()),
            accept_listener: IrqSpinLock::new(Weak::new()),
            accept_queued: AtomicBool::new(false),

            // Fast Retransmit - duplicate ACK tracking
            dup_ack_count: AtomicU16::new(0),
            last_ack_seq: AtomicU32::new(0),
        })
    }

    fn queue_established_accept(&self) {
        let listener = match self.accept_listener.lock().upgrade() {
            Some(listener) => listener,
            None => return,
        };
        let socket = match self.self_weak.upgrade() {
            Some(socket) => socket,
            None => return,
        };

        {
            let max_backlog = listener.max_backlog.load(Ordering::SeqCst);
            let mut pending = listener.pending_accept.lock();
            if pending.len() >= max_backlog {
                return;
            }
            if self.accept_queued.swap(true, Ordering::SeqCst) {
                return;
            }
            pending.push_back(socket);
        }

        {
            let self_ptr = self as *const TcpSocket;
            let mut pending_syn = listener.pending_syn.lock();
            pending_syn.retain(|socket| Arc::as_ptr(socket) != self_ptr);
        }

        if let Some(waker) = listener.accept_waker.lock().as_ref() {
            waker.wake_one();
        }
    }

    fn deliver_loopback_data(&self, data: &[u8]) -> Result<Option<usize>, SocketError> {
        let peer = match self.loopback_peer.lock().upgrade() {
            Some(peer) => peer,
            None => return Ok(None),
        };

        let count = {
            let mut recv_buf = peer.recv_buffer.lock();
            let count = data
                .len()
                .min(MAX_RECV_BUFFER_SIZE.saturating_sub(recv_buf.len()));
            if count == 0 && !data.is_empty() {
                return Err(SocketError::WouldBlock);
            }
            recv_buf.extend(&data[..count]);
            count
        };

        peer.bytes_received.add(count as u64);
        self.bytes_sent.add(count as u64);

        if let Some(waker) = peer.recv_waker.lock().as_ref() {
            waker.wake_one();
        }

        Ok(Some(count))
    }

    fn matches_peer(&self, src_ip: Ipv4Address, src_port: u16) -> bool {
        if self.get_state() == TcpState::Listen {
            return false;
        }

        let remote_ip = self.remote_ip.lock().clone();
        let remote_port = self.remote_port.load(Ordering::SeqCst);
        match remote_ip {
            Some(ip) => ip == src_ip && remote_port == src_port,
            None => false,
        }
    }

    fn ensure_local_ip(&self) {
        let mut local_ip = self.local_ip.lock();
        let needs_update = match *local_ip {
            Some(ip) => ip.0 == [0, 0, 0, 0],
            None => true,
        };
        if !needs_update {
            return;
        }

        let Some(manager) = self.network() else {
            return;
        };
        if let Some(default_iface) = manager.get_default_interface() {
            if let Some(ip_layer) = manager.get_layer("ip") {
                if let Some(ip) = ip_layer
                    .as_any()
                    .downcast_ref::<crate::network::ipv4::Ipv4Layer>()
                {
                    if let Some(addr) = ip.get_primary_ip(default_iface.name()) {
                        *local_ip = Some(addr);
                    }
                }
            }
        }
    }

    /// The network of this socket's TCP layer.
    fn network(&self) -> Option<Arc<crate::network::NetworkManager>> {
        self.tcp_layer.upgrade()?.network.get()
    }

    fn ensure_local_ip_for_destination(&self, destination: Ipv4Address) {
        let mut local_ip = self.local_ip.lock();
        if local_ip.as_ref().is_some_and(|ip| !ip.is_any()) {
            return;
        }

        if let Some(ip_layer) = self.network().and_then(|manager| manager.get_layer("ip"))
            && let Some(ipv4) = ip_layer
                .as_any()
                .downcast_ref::<crate::network::ipv4::Ipv4Layer>()
            && let Some((_, address, _)) = ipv4.select_source(destination)
        {
            *local_ip = Some(address);
        }
    }

    fn register_local_port(&self, port: u16) -> Result<(), SocketError> {
        let tcp_layer = self
            .tcp_layer
            .upgrade()
            .ok_or(SocketError::InvalidOperation)?;

        tcp_layer.register_port(port, self.self_weak.clone());
        Ok(())
    }

    /// Whether binding `address:port` would take a port another socket
    /// listens on, at the same address or one either of them covers
    /// (0.0.0.0). As on Linux, address reuse does not make a second
    /// listener.
    fn port_in_use(&self, address: Ipv4Address, port: u16) -> bool {
        let Some(tcp_layer) = self.tcp_layer.upgrade() else {
            return false;
        };
        let Some(sockets) = tcp_layer.registered_sockets(port) else {
            return false;
        };
        sockets
            .iter()
            .filter_map(|weak| weak.upgrade())
            .any(|socket| {
                if core::ptr::eq(Arc::as_ptr(&socket), self)
                    || socket.get_state() != TcpState::Listen
                {
                    return false;
                }
                match *socket.local_ip.lock() {
                    Some(theirs) => theirs.is_any() || address.is_any() || theirs == address,
                    None => true,
                }
            })
    }

    fn try_loopback_connect(&self, addr: Ipv4Address, port: u16) -> Result<bool, SocketError> {
        if addr.0[0] != 127 {
            return Ok(false);
        }

        let tcp_layer = self
            .tcp_layer
            .upgrade()
            .ok_or(SocketError::InvalidOperation)?;
        let listener = match tcp_layer.find_listening_socket(port) {
            Some(listener) => listener,
            None => return Ok(false),
        };

        let local_port = self.local_port.load(Ordering::SeqCst);
        if local_port == 0 {
            return Err(SocketError::InvalidOperation);
        }

        let local_ip = self
            .local_ip
            .lock()
            .clone()
            .unwrap_or(Ipv4Address::new(127, 0, 0, 1));
        let listener_ip = listener
            .local_ip
            .lock()
            .clone()
            .unwrap_or(Ipv4Address::new(127, 0, 0, 1));

        let child = TcpSocket::new(Arc::downgrade(&tcp_layer));
        *child.local_ip.lock() = Some(listener_ip);
        child.local_port.store(port, Ordering::SeqCst);
        *child.remote_ip.lock() = Some(local_ip);
        child.remote_port.store(local_port, Ordering::SeqCst);
        child.send_seq.store(1000, Ordering::SeqCst);
        child.send_unacked.store(1000, Ordering::SeqCst);
        child.recv_seq.store(1000, Ordering::SeqCst);
        child.recv_ack.store(1000, Ordering::SeqCst);

        *self.remote_ip.lock() = Some(listener_ip);
        self.remote_port.store(port, Ordering::SeqCst);
        self.send_seq.store(1000, Ordering::SeqCst);
        self.send_unacked.store(1000, Ordering::SeqCst);
        self.recv_seq.store(1000, Ordering::SeqCst);
        self.recv_ack.store(1000, Ordering::SeqCst);

        {
            let max_backlog = listener.max_backlog.load(Ordering::SeqCst);
            let mut pending = listener.pending_accept.lock();
            if pending.len() >= max_backlog {
                return Err(SocketError::ConnectionRefused);
            }
            child.set_state(TcpState::Established);
            child.accept_queued.store(true, Ordering::SeqCst);
            *child.loopback_peer.lock() = self.self_weak.clone();
            self.clear_pending_error();
            self.set_state(TcpState::Established);
            *self.loopback_peer.lock() = child.self_weak.clone();
            pending.push_back(child);
        }

        if let Some(waker) = listener.accept_waker.lock().as_ref() {
            waker.wake_one();
        }

        Ok(true)
    }

    fn allocate_ephemeral_port(&self) -> u16 {
        static NEXT_EPHEMERAL_PORT: AtomicU16 = AtomicU16::new(49152);

        let port = NEXT_EPHEMERAL_PORT.fetch_add(1, Ordering::SeqCst);
        if port == u16::MAX {
            NEXT_EPHEMERAL_PORT.store(49152, Ordering::SeqCst);
        }
        if port < 49152 { 49152 } else { port }
    }

    fn timeout_ms_to_ns(timeout_ms: u64) -> Option<u64> {
        if timeout_ms == 0 {
            None
        } else {
            Some(timeout_ms.saturating_mul(crate::timer::NANOSECONDS_PER_MILLISECOND))
        }
    }

    fn read_timeout_ns(&self) -> Option<u64> {
        Self::timeout_ms_to_ns(u64::from(self.read_timeout_ms.load(Ordering::SeqCst)))
    }

    fn write_timeout_ns(&self) -> Option<u64> {
        Self::timeout_ms_to_ns(u64::from(self.write_timeout_ms.load(Ordering::SeqCst)))
    }

    fn set_read_timeout_ms(&self, timeout_ms: usize) -> Result<(), SocketError> {
        if timeout_ms > MAX_SOCKET_TIMEOUT_MS {
            return Err(SocketError::InvalidArgument);
        }
        self.read_timeout_ms
            .store(timeout_ms as u32, Ordering::SeqCst);
        Ok(())
    }

    fn set_write_timeout_ms(&self, timeout_ms: usize) -> Result<(), SocketError> {
        if timeout_ms > MAX_SOCKET_TIMEOUT_MS {
            return Err(SocketError::InvalidArgument);
        }
        self.write_timeout_ms
            .store(timeout_ms as u32, Ordering::SeqCst);
        Ok(())
    }

    /// Get current TCP state
    pub fn get_state(&self) -> TcpState {
        *self.state.lock()
    }

    /// Set TCP state
    pub fn set_state(&self, new_state: TcpState) {
        *self.state.lock() = new_state;
    }

    fn clear_pending_error(&self) {
        self.pending_error.lock().take();
    }

    fn set_pending_error(&self, error: SocketError) {
        *self.pending_error.lock() = Some(error);
    }

    fn has_deferred_error(&self) -> bool {
        self.pending_error.lock().is_some()
    }

    fn take_deferred_error(&self) -> Option<SocketError> {
        self.pending_error.lock().take()
    }

    fn set_peer_mss(&self, advertised_mss: Option<u16>) {
        self.peer_mss.store(
            advertised_mss.unwrap_or(TCP_IPV4_DEFAULT_MSS),
            Ordering::SeqCst,
        );
    }

    fn effective_peer_mss(&self) -> usize {
        effective_tcp_mss(self.peer_mss.load(Ordering::SeqCst))
    }

    fn negotiate_window_scaling(&self, peer: Option<u8>) {
        self.peer_window_shift
            .store(peer.unwrap_or(0).min(14), Ordering::SeqCst);
        self.local_window_shift.store(
            if peer.is_some() {
                TCP_LOCAL_WINDOW_SHIFT
            } else {
                0
            },
            Ordering::SeqCst,
        );
        self.window_scaling.store(peer.is_some(), Ordering::SeqCst);
    }

    fn wire_receive_window(&self, syn: bool) -> u16 {
        let available = self.recv_window.load(Ordering::SeqCst);
        if syn {
            return available.min(u16::MAX as u32) as u16;
        }
        let shift = self.local_window_shift.load(Ordering::SeqCst);
        // Quantization can retract the current wire edge by less than one
        // scale unit (RFC 7323 section 2.4). Keep the maximum offered edge
        // separately and continue accepting its bytes within the real buffer.
        (available >> shift).min(u16::MAX as u32) as u16
    }

    /// Process incoming TCP segment
    ///
    /// # Arguments
    ///
    /// * `src_ip` - IPv4 source address of the segment.
    /// * `dst_ip` - Local IPv4 destination address of the segment.
    /// * `header` - Parsed fixed TCP header.
    /// * `data` - TCP application payload after any options.
    /// * `advertised_mss` - MSS option carried by a SYN, when present.
    pub fn process_segment(
        &self,
        src_ip: Ipv4Address,
        dst_ip: Ipv4Address,
        header: TcpHeader,
        data: &[u8],
        advertised_mss: Option<u16>,
        advertised_scale: Option<u8>,
    ) {
        let current_state = self.get_state();
        let src_port = header.src_port;
        let dst_port = header.dst_port;
        if should_log_tcp_https(src_port, dst_port) {
            let seq = header.seq_number;
            let ack = header.ack_number;
            let flags = header.flags();
            let expected = self.recv_seq.load(Ordering::SeqCst);
            let send_unacked = self.send_unacked.load(Ordering::SeqCst);
            let send_seq = self.send_seq.load(Ordering::SeqCst);
            crate::println!(
                "[tcp] rx {}.{}.{}.{}:{} -> local:{} state={:?} flags=0x{:02x} seq={} ack={} len={} expected={} send={}..{}",
                src_ip.0[0],
                src_ip.0[1],
                src_ip.0[2],
                src_ip.0[3],
                src_port,
                dst_port,
                current_state,
                flags,
                seq,
                ack,
                data.len(),
                expected,
                send_unacked,
                send_seq
            );
        }

        match current_state {
            TcpState::Listen => {
                if header.flags() & tcp_flags::SYN != 0 {
                    let tcp_layer = match self.tcp_layer.upgrade() {
                        Some(layer) => layer,
                        None => return,
                    };

                    let child = TcpSocket::new(Arc::downgrade(&tcp_layer));
                    let local_port = self.local_port.load(Ordering::SeqCst);
                    if local_port == 0 {
                        return;
                    }

                    if let Some(local_ip) = self
                        .local_ip
                        .lock()
                        .clone()
                        .filter(|address| !address.is_any())
                    {
                        *child.local_ip.lock() = Some(local_ip);
                    } else if !dst_ip.is_any() {
                        *child.local_ip.lock() = Some(dst_ip);
                    } else {
                        child.ensure_local_ip();
                    }

                    child.local_port.store(local_port, Ordering::SeqCst);
                    *child.accept_listener.lock() = self.self_weak.clone();
                    child.handle_syn_received(src_ip, header, advertised_mss, advertised_scale);
                    tcp_layer.register_port(local_port, child.self_weak.clone());
                    self.pending_syn.lock().push_back(Arc::clone(&child));
                }
            }
            TcpState::SynSent => {
                if header.flags() & (tcp_flags::SYN | tcp_flags::ACK)
                    == (tcp_flags::SYN | tcp_flags::ACK)
                {
                    // Received SYN-ACK, move to ESTABLISHED
                    if header.ack_number == self.send_seq.load(Ordering::SeqCst) {
                        self.handle_syn_ack_received(
                            src_ip,
                            header,
                            advertised_mss,
                            advertised_scale,
                        );
                    }
                } else if header.flags() & tcp_flags::RST != 0 {
                    // Received RST, abort connection
                    self.handle_rst();
                }
            }
            TcpState::SynReceived => {
                if header.flags() & tcp_flags::RST != 0 {
                    self.handle_rst();
                    return;
                }

                if header.flags() & tcp_flags::ACK != 0 {
                    let expected_ack = self.send_seq.load(Ordering::SeqCst);
                    let ack_number = header.ack_number;
                    if ack_number == expected_ack {
                        self.process_ack(&header, false);
                        self.set_state(TcpState::Established);
                        self.queue_established_accept();

                        if !data.is_empty() {
                            self.handle_data_segment(src_ip, header, data);
                        } else if header.flags() & tcp_flags::FIN != 0 {
                            self.handle_fin(src_ip, header);
                        }
                    } else if should_log_tcp_https(src_port, dst_port) {
                        crate::println!(
                            "[tcp] syn-received ACK mismatch: ack={} expected={}",
                            ack_number,
                            expected_ack
                        );
                    }
                }
            }
            state if tcp_receive_side_open(state) => {
                if data.is_empty() {
                    self.handle_control_segment(src_ip, header);
                } else {
                    self.handle_data_segment(src_ip, header, data);
                }
            }
            TcpState::CloseWait | TcpState::Closing | TcpState::LastAck => {
                if data.is_empty() {
                    self.handle_control_segment(src_ip, header);
                }
            }
            _ => {}
        }
    }

    /// Handle incoming SYN (SYN-RECEIVED state)
    fn handle_syn_received(
        &self,
        src_ip: Ipv4Address,
        header: TcpHeader,
        advertised_mss: Option<u16>,
        advertised_scale: Option<u8>,
    ) {
        // Store remote address
        *self.remote_ip.lock() = Some(src_ip);
        self.remote_port.store(header.src_port, Ordering::SeqCst);

        // Track peer sequence and our initial sequence
        let initial_seq = 1000u32;
        let next_recv = header.seq_number.wrapping_add(1);
        self.send_seq
            .store(initial_seq.wrapping_add(1), Ordering::SeqCst);
        self.send_unacked.store(initial_seq, Ordering::SeqCst);
        self.recv_seq.store(next_recv, Ordering::SeqCst);
        self.recv_ack.store(next_recv, Ordering::SeqCst);
        self.set_peer_mss(advertised_mss);
        self.negotiate_window_scaling(advertised_scale);
        self.peer_window
            .lock()
            .update(header.seq_number, 0, header.window_size as u32);
        self.set_state(TcpState::SynReceived);

        // Send SYN-ACK
        let local_port = self.local_port.load(Ordering::SeqCst);
        let remote_port = header.src_port;
        let mut syn_ack = TcpHeader::new(local_port, remote_port);
        syn_ack.seq_number = initial_seq;
        syn_ack.ack_number = next_recv;
        syn_ack.set_flags(tcp_flags::SYN | tcp_flags::ACK);
        let (options, length) = tcp_syn_options(advertised_scale.map(|_| TCP_LOCAL_WINDOW_SHIFT));
        let _ =
            self.send_segment_with_options(src_ip, syn_ack, &options[..length], &[], false, false);
    }

    /// Handle received SYN-ACK (move to ESTABLISHED)
    fn handle_syn_ack_received(
        &self,
        src_ip: Ipv4Address,
        header: TcpHeader,
        advertised_mss: Option<u16>,
        advertised_scale: Option<u8>,
    ) {
        *self.remote_ip.lock() = Some(src_ip);
        self.remote_port.store(header.src_port, Ordering::SeqCst);

        let next_recv = header.seq_number.wrapping_add(1);
        self.recv_seq.store(next_recv, Ordering::SeqCst);
        self.recv_ack.store(next_recv, Ordering::SeqCst);
        self.set_peer_mss(advertised_mss);
        self.negotiate_window_scaling(advertised_scale);

        // Advance our sequence number past the SYN we sent
        let acked = header.ack_number;
        self.process_ack(&header, false);

        self.clear_pending_error();
        self.set_state(TcpState::Established);
        if let Some(waker) = self.send_waker.lock().as_ref() {
            waker.wake_all();
        }

        self.send_ack(src_ip, header.src_port, next_recv);
    }

    /// Handle RST (Reset) - properly cleanup connection
    fn handle_rst(&self) {
        let state = self.get_state();
        self.rx_notify_pending.store(false, Ordering::SeqCst);
        match state {
            TcpState::Closed | TcpState::Listen => {}
            TcpState::SynSent => self.set_pending_error(SocketError::ConnectionRefused),
            _ => self.set_pending_error(SocketError::ConnectionReset),
        }

        // Cancel retransmission timers
        self.cancel_retrans_timer();
        self.cancel_persist_timer();

        // Clear send buffer
        self.send_buffer.lock().clear();

        // Clear receive buffer
        self.recv_buffer.lock().clear();

        // Clear unacked segments
        self.unacked_segments.lock().clear();

        // Clear out-of-order segments
        self.out_of_order.lock().clear();

        // Reset sequence numbers
        self.send_seq.store(0, Ordering::SeqCst);
        self.send_unacked.store(0, Ordering::SeqCst);
        self.recv_seq.store(0, Ordering::SeqCst);
        self.recv_ack.store(0, Ordering::SeqCst);

        // Reset window sizes
        *self.peer_window.lock() = PeerWindow::new();
        self.cancel_persist_timer();
        self.recv_window
            .store(MAX_RECV_BUFFER_SIZE as u32, Ordering::SeqCst);
        self.negotiate_window_scaling(None);
        *self.advertised_recv_edge.lock() = None;
        self.peer_mss.store(TCP_IPV4_DEFAULT_MSS, Ordering::SeqCst);

        // Reset RTO state
        self.timing.reset();
        self.retrans_count.store(0, Ordering::SeqCst);

        // Clear addresses
        *self.local_ip.lock() = None;
        *self.remote_ip.lock() = None;
        self.local_port.store(0, Ordering::SeqCst);
        self.remote_port.store(0, Ordering::SeqCst);

        // Set state to Closed
        self.set_state(TcpState::Closed);
        if let Some(waker) = self.send_waker.lock().as_ref() {
            waker.wake_all();
        }
        if let Some(waker) = self.recv_waker.lock().as_ref() {
            waker.wake_all();
        }
    }

    /// Handle control segment (ACK, FIN, RST)
    fn handle_control_segment(&self, src_ip: Ipv4Address, header: TcpHeader) {
        if header.flags() & tcp_flags::RST != 0 {
            self.handle_rst();
            return;
        }

        let expected = self.recv_seq.load(Ordering::SeqCst);
        let available = self.recv_window.load(Ordering::SeqCst);
        if header.flags() & tcp_flags::SYN != 0
            || seq_before(header.seq_number, expected)
            || (header.seq_number != expected
                && header.seq_number.wrapping_sub(expected) >= available)
        {
            self.send_ack(src_ip, header.src_port, expected);
            return;
        }
        if header.flags() & tcp_flags::ACK != 0 {
            self.process_ack(&header, header.flags() == tcp_flags::ACK);
        }
        if header.flags() & tcp_flags::FIN != 0 {
            self.handle_fin(src_ip, header);
        }
    }

    /// Handle ACKs that advance TCP close state.
    fn handle_close_ack(&self, ack_number: u32) -> bool {
        let send_seq = self.send_seq.load(Ordering::SeqCst);
        if !is_seq_acknowledged(send_seq, ack_number) {
            return false;
        }

        match self.get_state() {
            TcpState::FinWait1 => self.set_state(TcpState::FinWait2),
            TcpState::Closing => self.set_state(TcpState::TimeWait),
            TcpState::LastAck => self.set_state(TcpState::Closed),
            _ => return false,
        }
        true
    }

    /// Handle data segment
    fn handle_data_segment(&self, src_ip: Ipv4Address, header: TcpHeader, data: &[u8]) {
        if header.flags() & tcp_flags::RST != 0 {
            self.handle_rst();
            return;
        }

        // Check sequence number
        let expected_seq = self.recv_seq.load(Ordering::SeqCst);
        let mut segment_seq = header.seq_number;
        let mut payload = data;
        let segment_end = segment_seq.wrapping_add(payload.len() as u32);

        // Old segment (duplicate) - send ACK
        if seq_before_or_equal(segment_end, expected_seq) {
            if should_log_tcp_https(header.src_port, header.dst_port) {
                crate::println!(
                    "[tcp] drop duplicate seq={} end={} expected={} len={}",
                    segment_seq,
                    segment_end,
                    expected_seq,
                    payload.len()
                );
            }
            self.send_ack(src_ip, header.src_port, expected_seq);
            return;
        }

        // Partially duplicate segment - trim the bytes we already accepted.
        if seq_before(segment_seq, expected_seq) {
            let skip = expected_seq.wrapping_sub(segment_seq) as usize;
            if skip >= payload.len() {
                if should_log_tcp_https(header.src_port, header.dst_port) {
                    crate::println!(
                        "[tcp] drop fully overlapped seq={} expected={} len={} skip={}",
                        segment_seq,
                        expected_seq,
                        payload.len(),
                        skip
                    );
                }
                self.send_ack(src_ip, header.src_port, expected_seq);
                return;
            }
            if should_log_tcp_https(header.src_port, header.dst_port) {
                crate::println!(
                    "[tcp] trim overlap seq={} expected={} len={} skip={}",
                    segment_seq,
                    expected_seq,
                    payload.len(),
                    skip
                );
            }
            payload = &payload[skip..];
            segment_seq = expected_seq;
        }

        // Out-of-order segment - buffer it
        if seq_after(segment_seq, expected_seq) {
            if !payload.is_empty() {
                let mut out_of_order = self.out_of_order.lock();
                // Check if segment already buffered
                if !out_of_order.contains_key(&segment_seq) {
                    // Check out-of-order buffer limit
                    if out_of_order.len() < 128 {
                        let ooo_seg = OutOfOrderSegment {
                            seq: segment_seq,
                            data: payload.to_vec(),
                            flags: header.flags(),
                        };
                        out_of_order.insert(segment_seq, ooo_seg);
                    }
                }
                if should_log_tcp_https(header.src_port, header.dst_port) {
                    crate::println!(
                        "[tcp] queue ooo seq={} expected={} len={} ooo_count={}",
                        segment_seq,
                        expected_seq,
                        payload.len(),
                        out_of_order.len()
                    );
                }
                drop(out_of_order);

                // Send ACK for expected sequence
                self.send_ack(src_ip, header.src_port, expected_seq);
            }

            // Process ACK if present
            if header.flags() & tcp_flags::ACK != 0 {
                self.process_ack(&header, false);
            }
            return;
        }

        // In-order segment (segment_seq == expected_seq)
        if !payload.is_empty() {
            let mut recv_buf = self.recv_buffer.lock();

            // Check receive buffer limit - drop data if full (should update window to 0)
            if recv_buf.len() + payload.len() > MAX_RECV_BUFFER_SIZE {
                // Buffer full - send ACK with window=0 to stop sender
                if should_log_tcp_https(header.src_port, header.dst_port) {
                    crate::println!(
                        "[tcp] drop recv full seq={} expected={} len={} recv_len={}",
                        segment_seq,
                        expected_seq,
                        payload.len(),
                        recv_buf.len()
                    );
                }
                self.recv_window.store(0, Ordering::SeqCst);
                drop(recv_buf);
                self.send_ack(src_ip, header.src_port, expected_seq);
                return;
            }

            recv_buf.extend(payload);
            let mut next_seq = expected_seq.wrapping_add(payload.len() as u32);
            let mut reassembled_fin = false;

            // Check if we can reassemble from out-of-order buffer
            let mut out_of_order = self.out_of_order.lock();
            loop {
                // Remove and process next consecutive segment from out-of-order buffer
                if let Some((seq, ooo_seg)) = out_of_order.first_key_value() {
                    let seq = *seq;
                    let seg_end = seq.wrapping_add(ooo_seg.data.len() as u32);
                    if seq_after(seq, next_seq) {
                        // Gap found, stop reassembly.
                        break;
                    }

                    let ooo_seg = out_of_order.remove(&seq).unwrap();
                    if seq_before_or_equal(seg_end, next_seq) {
                        if (ooo_seg.flags & tcp_flags::FIN) != 0 && seg_end == next_seq {
                            reassembled_fin = true;
                        }
                        // Entire buffered segment is already covered.
                        continue;
                    }

                    let skip = next_seq.wrapping_sub(seq) as usize;
                    let new_data = &ooo_seg.data[skip..];

                    // Check buffer limit before adding out-of-order data
                    if recv_buf.len() + new_data.len() <= MAX_RECV_BUFFER_SIZE {
                        recv_buf.extend(new_data);
                        next_seq = next_seq.wrapping_add(new_data.len() as u32);
                        if (ooo_seg.flags & tcp_flags::FIN) != 0 && seg_end == next_seq {
                            reassembled_fin = true;
                        }
                    } else {
                        // Buffer full, stop reassembly
                        break;
                    }
                } else {
                    // No more out-of-order segments
                    break;
                }
            }
            drop(out_of_order);

            // Update receive window based on remaining buffer space
            let available = MAX_RECV_BUFFER_SIZE.saturating_sub(recv_buf.len());
            self.recv_window.store(available as u32, Ordering::SeqCst);

            self.recv_seq.store(next_seq, Ordering::SeqCst);
            self.recv_ack.store(next_seq, Ordering::SeqCst);
            if should_log_tcp_https(header.src_port, header.dst_port) {
                crate::println!(
                    "[tcp] accept data seq={} len={} next={} recv_len={}",
                    segment_seq,
                    payload.len(),
                    next_seq,
                    recv_buf.len()
                );
            }
            drop(recv_buf);

            if (header.flags() & tcp_flags::FIN != 0) || reassembled_fin {
                self.rx_notify_pending.store(false, Ordering::SeqCst);
                self.finish_in_order_fin(src_ip, header, next_seq.wrapping_add(1));
            } else {
                // ACK and reader wake are coalesced by the driver RX batch.
                self.notify_received_data(src_ip, header.src_port, next_seq);
            }

            // Update received bytes
            self.bytes_received.add(payload.len() as u64);
        }

        // Process ACK if present
        if header.flags() & tcp_flags::ACK != 0 {
            self.process_ack(&header, false);
        }
    }

    /// Handle FIN segment
    fn handle_fin(&self, src_ip: Ipv4Address, header: TcpHeader) {
        let current_state = self.get_state();
        self.rx_notify_pending.store(false, Ordering::SeqCst);
        let expected = self.recv_seq.load(Ordering::SeqCst);
        if header.seq_number != expected {
            if seq_after(header.seq_number, expected) {
                let mut pending = self.out_of_order.lock();
                if pending.len() < 128 {
                    pending
                        .entry(header.seq_number)
                        .or_insert_with(|| OutOfOrderSegment {
                            seq: header.seq_number,
                            data: Vec::new(),
                            flags: header.flags(),
                        });
                }
            }
            self.send_ack(src_ip, header.src_port, expected);
            return;
        }
        let ack_seq = header.seq_number.wrapping_add(1);
        self.recv_seq.store(ack_seq, Ordering::SeqCst);
        self.recv_ack.store(ack_seq, Ordering::SeqCst);
        self.send_ack(src_ip, header.src_port, ack_seq);

        let local_fin_acknowledged = (header.flags() & tcp_flags::ACK) != 0
            && is_seq_acknowledged(self.send_seq.load(Ordering::SeqCst), header.ack_number);
        let next_state = state_after_peer_fin(current_state, local_fin_acknowledged);
        if next_state != current_state {
            self.set_state(next_state);
        }
        if let Some(waker) = self.recv_waker.lock().as_ref() {
            waker.wake_all();
        }
    }

    fn process_ack(&self, header: &TcpHeader, duplicate_candidate: bool) {
        let ack = header.ack_number;
        let previous = self.send_unacked.load(Ordering::SeqCst);
        let next = self.send_seq.load(Ordering::SeqCst);
        if seq_before(ack, previous) || seq_after(ack, next) {
            return;
        }
        let ack_pending = self.ack_input_pending.load(Ordering::SeqCst);
        if RX_BATCH_DEPTH.load(Ordering::SeqCst) != 0
            && tcp_send_side_open(self.get_state())
            && (ack_pending || seq_after(ack, previous))
            && header.flags() & (tcp_flags::SYN | tcp_flags::FIN | tcp_flags::RST) == 0
        {
            let mut deferred = DEFERRED_ACK_SOCKETS.lock();
            if RX_BATCH_DEPTH.load(Ordering::SeqCst) != 0 {
                let mut stored = self.deferred_ack_header.lock();
                if stored
                    .as_ref()
                    .is_none_or(|old| seq_after(ack, old.ack_number))
                {
                    *stored = Some(*header);
                }
                drop(stored);
                self.ack_input_pending.store(true, Ordering::SeqCst);
                self.register_ack_deferred_locked(&mut deferred);
                return;
            }
        }
        self.process_ack_now(header, duplicate_candidate, true);
    }

    fn process_ack_now(&self, header: &TcpHeader, duplicate_candidate: bool, defer_wake: bool) {
        let _profile = net_profile::begin(net_profile::Stage::TcpAckInput, 0, 0);
        let ack = header.ack_number;
        let previous = self.send_unacked.load(Ordering::SeqCst);
        let next = self.send_seq.load(Ordering::SeqCst);
        if seq_before(ack, previous) || seq_after(ack, next) {
            return;
        }
        let shift = if header.flags() & tcp_flags::SYN != 0 {
            0
        } else {
            self.peer_window_shift.load(Ordering::SeqCst)
        };
        let (changed, reopened) = {
            let _profile = net_profile::begin(net_profile::Stage::TcpAckWindow, 0, 0);
            let mut window = self.peer_window.lock();
            let closed = window.bytes == 0;
            let changed =
                window.update(header.seq_number, ack, (header.window_size as u32) << shift);
            (changed, closed && window.bytes != 0)
        };
        let _drain_profile = net_profile::begin(net_profile::Stage::TcpAckDrain, 0, 0);
        if seq_after(ack, previous) {
            let mut buffer = self.send_buffer.lock();
            let count = ack.wrapping_sub(previous) as usize;
            let count = count.min(buffer.len());
            drop(buffer.drain(..count));
            self.send_unacked.store(ack, Ordering::SeqCst);
        }
        drop(_drain_profile);
        let _segments_profile = net_profile::begin(net_profile::Stage::TcpAckSegments, 0, 0);
        self.stop_rtt_measurement(ack);
        self.remove_acked_segments(ack);
        let close_changed = self.handle_close_ack(ack);
        drop(_segments_profile);
        if duplicate_candidate
            && !changed
            && ack == self.last_ack_seq.load(Ordering::SeqCst)
            && ack != next
        {
            if self.dup_ack_count.fetch_add(1, Ordering::SeqCst) >= 2 {
                self.fast_retransmit();
                self.dup_ack_count.store(0, Ordering::SeqCst);
            }
        } else {
            self.last_ack_seq.store(ack, Ordering::SeqCst);
            self.dup_ack_count.store(0, Ordering::SeqCst);
        }
        if self.peer_window.lock().bytes != 0 {
            self.cancel_persist_timer();
            if reopened {
                let head = self
                    .unacked_segments
                    .lock()
                    .front()
                    .map(|segment| segment.seq);
                if let Some(seq) = head {
                    self.schedule_retrans_timer(seq);
                }
            }
        }
        // Bulk receives carry an ACK on nearly every data segment, often
        // without acknowledging any new outbound bytes. Payload delivery has
        // its own read wake. Only changes visible to write/poll readiness need
        // this additional broadcast; duplicates still drive fast retransmit.
        if seq_after(ack, previous) || changed || close_changed {
            let _profile = net_profile::begin(net_profile::Stage::TcpAckNotify, 0, 0);
            if defer_wake {
                self.notify_write_waiters();
            } else {
                self.notify_write_waiters_now();
            }
        }
    }

    fn notify_write_waiters_now(&self) {
        if let Some(waker) = self.send_waker.lock().as_ref() {
            waker.wake_all();
        }
        // A combined read/write poll sleeps on recv_waker. A window update
        // must wake that registration even if no response bytes arrived.
        if let Some(waker) = self.recv_waker.lock().as_ref() {
            waker.wake_all();
        }
    }

    fn notify_write_waiters(&self) {
        if RX_BATCH_DEPTH.load(Ordering::SeqCst) != 0 {
            let mut deferred = DEFERRED_RX_SOCKETS.lock();
            if RX_BATCH_DEPTH.load(Ordering::SeqCst) != 0 {
                self.write_notify_pending.store(true, Ordering::SeqCst);
                self.register_deferred_locked(&mut deferred);
                return;
            }
        }
        self.notify_write_waiters_now();
    }

    fn register_deferred_locked(&self, deferred: &mut Vec<Weak<TcpSocket>>) {
        if !self.deferred_notify_registered.swap(true, Ordering::SeqCst) {
            deferred.push(self.self_weak.clone());
        }
    }

    fn register_ack_deferred_locked(&self, deferred: &mut Vec<Weak<TcpSocket>>) {
        if !self.ack_deferred_registered.swap(true, Ordering::SeqCst) {
            deferred.push(self.self_weak.clone());
        }
    }

    fn wake_receive_waiter(&self) {
        let _profile = net_profile::begin(net_profile::Stage::TcpWake, 0, 0);
        if let Some(waker) = self.recv_waker.lock().as_ref() {
            waker.wake_one();
        }
    }

    /// Acknowledge delivered payload. Driver RX workers defer this per batch so
    /// a stream of full-sized segments does not need one virtio doorbell and
    /// scheduler wake per segment. Control and out-of-order paths still send
    /// their ACKs immediately.
    fn notify_received_data(&self, dest_ip: Ipv4Address, dest_port: u16, ack_seq: u32) {
        if RX_BATCH_DEPTH.load(Ordering::SeqCst) != 0 {
            let mut deferred = DEFERRED_RX_SOCKETS.lock();
            if RX_BATCH_DEPTH.load(Ordering::SeqCst) != 0 {
                self.rx_notify_pending.store(true, Ordering::SeqCst);
                self.register_deferred_locked(&mut deferred);
                return;
            }
        }
        self.wake_receive_waiter();
        self.send_ack(dest_ip, dest_port, ack_seq);
    }

    fn flush_deferred_rx(&self) {
        let receive_pending = self.rx_notify_pending.swap(false, Ordering::SeqCst);
        let write_pending = self.write_notify_pending.swap(false, Ordering::SeqCst);
        if receive_pending {
            self.wake_receive_waiter();
            if let Some(dest_ip) = self.remote_ip.lock().clone() {
                let dest_port = self.remote_port.load(Ordering::SeqCst);
                if dest_port != 0 && tcp_receive_side_open(self.get_state()) {
                    self.send_ack(dest_ip, dest_port, self.recv_ack.load(Ordering::SeqCst));
                }
            }
        }
        if write_pending {
            self.notify_write_waiters_now();
        }
    }

    fn flush_deferred_ack_input(&self) {
        if !self.ack_input_pending.swap(false, Ordering::SeqCst) {
            return;
        }
        if let Some(header) = self.deferred_ack_header.lock().take() {
            if tcp_send_side_open(self.get_state()) {
                self.process_ack_now(&header, false, false);
            }
        }
    }

    fn peer_send_credit(&self) -> usize {
        let window = self.peer_window.lock().bytes;
        let unacked = self.send_unacked.load(Ordering::SeqCst);
        let next = self.send_seq.load(Ordering::SeqCst);
        window.saturating_sub(next.wrapping_sub(unacked)) as usize
    }

    fn writable_capacity(&self) -> usize {
        if self.driver_tx_blocked.load(Ordering::Acquire) || !tcp_send_side_open(self.get_state()) {
            return 0;
        }
        if let Some(peer) = self.loopback_peer.lock().upgrade() {
            return MAX_RECV_BUFFER_SIZE.saturating_sub(peer.recv_buffer.lock().len());
        }
        let local = MAX_SEND_BUFFER_SIZE.saturating_sub(self.send_buffer.lock().len());
        let slots = MAX_UNACKED_SEGMENTS.saturating_sub(self.unacked_segments.lock().len());
        local
            .min(self.peer_send_credit())
            .min(slots * self.effective_peer_mss())
    }

    fn cancel_persist_timer(&self) {
        let active = self.persist_timer.lock().take();
        self.persist_delay_ms.store(0, Ordering::SeqCst);
        if let Some(active) = active {
            crate::timer::cancel_timer(active.handle);
        }
    }

    fn schedule_persist_timer(&self) {
        if !tcp_send_side_open(self.get_state()) || self.peer_window.lock().bytes != 0 {
            return;
        }
        let mut active = self.persist_timer.lock();
        if active.is_some() {
            return;
        }
        let mut delay = self.persist_delay_ms.load(Ordering::SeqCst);
        if delay == 0 {
            delay = (self.get_rto_ns() / crate::timer::NANOSECONDS_PER_MILLISECOND)
                .clamp(200, 60_000) as u32;
            self.persist_delay_ms.store(delay, Ordering::SeqCst);
        }
        let handler: Arc<dyn crate::timer::TimerHandler> = Arc::new(PersistTimer {
            socket: self.self_weak.clone(),
        });
        let expires =
            crate::timer::get_time_ns().saturating_add(crate::timer::ms_to_ns(delay as u64));
        let handle =
            crate::timer::add_timer(expires, crate::timer::TimerPrecision::Normal, &handler, 0);
        *active = Some(ActiveRetransTimer { handle, handler });
    }

    fn probe_zero_window(&self) {
        if !tcp_send_side_open(self.get_state()) || self.peer_window.lock().bytes != 0 {
            return;
        }
        let remote = *self.remote_ip.lock();
        if let Some(ip) = remote {
            let mut header = TcpHeader::new(
                self.local_port.load(Ordering::SeqCst),
                self.remote_port.load(Ordering::SeqCst),
            );
            // An already acknowledged sequence elicits an ACK/window update;
            // never advance SND.NXT or insert invented application bytes.
            header.seq_number = self.send_unacked.load(Ordering::SeqCst).wrapping_sub(1);
            header.ack_number = self.recv_ack.load(Ordering::SeqCst);
            header.set_flags(tcp_flags::ACK);
            let _ = self.send_segment(ip, header, &[0], false, true);
        }
        self.persist_delay_ms
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                Some(value.saturating_mul(2).min(60_000))
            })
            .ok();
        self.schedule_persist_timer();
    }

    /// Fast Retransmit - immediately retransmit unacknowledged segments
    fn fast_retransmit(&self) {
        let first_seg = { self.unacked_segments.lock().front().cloned() };
        let Some(first_seg) = first_seg else {
            return;
        };
        let Some(dest_ip) = self.remote_ip.lock().clone() else {
            return;
        };

        let dest_port = self.remote_port.load(Ordering::SeqCst);
        let local_port = self.local_port.load(Ordering::SeqCst);
        let mut header = TcpHeader::new(local_port, dest_port);
        header.seq_number = first_seg.seq;
        header.ack_number = self.recv_ack.load(Ordering::SeqCst);
        header.set_flags(first_seg.flags);

        // An ACK after retransmission cannot identify which transmission it
        // acknowledges, so Karn's algorithm excludes it from RTT sampling.
        self.timing.cancel_measurement();
        let _ = self.send_segment_with_options(
            dest_ip,
            header,
            &first_seg.options,
            &first_seg.data,
            false,
            true,
        );

        let rearm_seq = {
            let mut unacked = self.unacked_segments.lock();
            let Some(current_head) = unacked.front_mut() else {
                return;
            };
            if current_head.seq != first_seg.seq {
                return;
            }
            current_head.tx_count = current_head.tx_count.saturating_add(1);
            current_head.last_tx_time = crate::timer::get_time_ns();
            Some(current_head.seq)
        };

        self.retrans_count.store(1, Ordering::SeqCst);
        if let Some(seq) = rearm_seq {
            self.schedule_retrans_timer(seq);
        }
    }

    /// Send SYN packet
    fn send_syn(&self, dest_ip: Ipv4Address, dest_port: u16) {
        let local_port = self.local_port.load(Ordering::SeqCst);

        let initial_seq = 1000;
        self.send_seq.store(initial_seq, Ordering::SeqCst);
        self.send_unacked.store(initial_seq, Ordering::SeqCst);

        let mut header = TcpHeader::new(local_port, dest_port);
        header.seq_number = initial_seq;
        header.set_flags(tcp_flags::SYN);

        self.negotiate_window_scaling(None);
        self.set_state(TcpState::SynSent);
        let (options, length) = tcp_syn_options(Some(TCP_LOCAL_WINDOW_SHIFT));
        let _ =
            self.send_segment_with_options(dest_ip, header, &options[..length], &[], true, false);
    }

    /// Send SYN-ACK packet
    fn send_syn_ack(&self, dest_ip: Ipv4Address, dest_port: u16, their_seq: u32, ack_seq: u32) {
        let local_port = self.local_port.load(Ordering::SeqCst);

        let mut header = TcpHeader::new(local_port, dest_port);
        header.seq_number = their_seq;
        header.ack_number = ack_seq;
        header.set_flags(tcp_flags::SYN | tcp_flags::ACK);

        let (options, length) = tcp_syn_options(
            self.window_scaling
                .load(Ordering::SeqCst)
                .then_some(TCP_LOCAL_WINDOW_SHIFT),
        );
        let _ =
            self.send_segment_with_options(dest_ip, header, &options[..length], &[], false, false);
        self.set_state(TcpState::SynReceived);
    }

    /// Send ACK packet
    fn send_ack(&self, dest_ip: Ipv4Address, dest_port: u16, ack_seq: u32) {
        let _profile = net_profile::begin(net_profile::Stage::TcpAckSend, 0, 0);
        let local_port = self.local_port.load(Ordering::SeqCst);
        let send_seq = self.send_seq.load(Ordering::SeqCst);

        let mut header = TcpHeader::new(local_port, dest_port);
        header.seq_number = send_seq;
        header.ack_number = ack_seq;
        header.set_flags(tcp_flags::ACK);

        let _ = self.send_segment(dest_ip, header, &[], false, false);
    }

    fn update_recv_window_after_drain(&self, buffered_len: usize) -> bool {
        let available = MAX_RECV_BUFFER_SIZE.saturating_sub(buffered_len);
        self.recv_window.store(available as u32, Ordering::SeqCst);
        let new_window = (self.wire_receive_window(false) as u32)
            << self.local_window_shift.load(Ordering::SeqCst);
        receive_window_update_needed(
            *self.advertised_recv_edge.lock(),
            self.recv_ack.load(Ordering::SeqCst),
            new_window,
        )
    }

    fn record_advertised_recv_window(&self, header: &TcpHeader) {
        if header.flags() & tcp_flags::ACK == 0 {
            return;
        }
        let shift = if header.flags() & tcp_flags::SYN != 0 {
            0
        } else {
            self.local_window_shift.load(Ordering::SeqCst)
        };
        let edge = header
            .ack_number
            .wrapping_add((header.window_size as u32) << shift);
        let mut advertised = self.advertised_recv_edge.lock();
        // Concurrent ACK publication may finish out of order. Never move the
        // peer's known edge backwards, including across sequence-number wrap.
        if advertised.is_none_or(|previous| seq_after(edge, previous)) {
            *advertised = Some(edge);
        }
    }

    fn send_window_update_ack(&self) {
        if !tcp_receive_side_open(self.get_state()) {
            return;
        }
        self.rx_notify_pending.store(false, Ordering::SeqCst);
        let dest_ip = match self.remote_ip.lock().clone() {
            Some(ip) => ip,
            None => return,
        };
        let dest_port = self.remote_port.load(Ordering::SeqCst);
        if dest_port == 0 {
            return;
        }
        let ack_seq = self.recv_ack.load(Ordering::SeqCst);
        self.send_ack(dest_ip, dest_port, ack_seq);
    }

    /// Send FIN packet
    fn send_fin(&self) {
        let dest_ip = self.remote_ip.lock().clone().unwrap();
        let dest_port = self.remote_port.load(Ordering::SeqCst);
        let local_port = self.local_port.load(Ordering::SeqCst);

        let send_seq = self.send_seq.load(Ordering::SeqCst);
        let recv_seq = self.recv_seq.load(Ordering::SeqCst);
        let current_state = self.get_state();

        let mut header = TcpHeader::new(local_port, dest_port);
        header.seq_number = send_seq;
        header.ack_number = recv_seq;
        header.set_flags(tcp_flags::FIN | tcp_flags::ACK);

        let _ = self.send_segment(dest_ip, header, &[], true, false);
        if current_state == TcpState::CloseWait {
            self.set_state(TcpState::LastAck);
        } else {
            self.set_state(TcpState::FinWait1);
        }
    }

    /// Send FIN-ACK packet
    fn send_fin_ack(&self) {
        let dest_ip = self.remote_ip.lock().clone().unwrap();
        let dest_port = self.remote_port.load(Ordering::SeqCst);
        let local_port = self.local_port.load(Ordering::SeqCst);
        let send_seq = self.send_seq.load(Ordering::SeqCst);
        let recv_seq = self.recv_seq.load(Ordering::SeqCst);

        let mut header = TcpHeader::new(local_port, dest_port);
        header.seq_number = send_seq;
        header.ack_number = recv_seq;
        header.set_flags(tcp_flags::FIN | tcp_flags::ACK);

        let _ = self.send_segment(dest_ip, header, &[], true, false);
    }

    /// Send TCP segment through IP layer
    fn send_segment(
        &self,
        dest_ip: Ipv4Address,
        header: TcpHeader,
        data: &[u8],
        update_seq: bool,
        is_retransmit: bool,
    ) -> Result<(), SocketError> {
        self.send_segment_with_options(dest_ip, header, &[], data, update_seq, is_retransmit)
    }

    fn send_segment_with_options(
        &self,
        dest_ip: Ipv4Address,
        mut header: TcpHeader,
        options: &[u8],
        data: &[u8],
        update_seq: bool,
        is_retransmit: bool,
    ) -> Result<(), SocketError> {
        if !options.len().is_multiple_of(4) || TCP_HEADER_SIZE + options.len() > 60 {
            return Err(SocketError::InvalidArgument);
        }
        self.ensure_local_ip_for_destination(dest_ip);
        let mut local_ip = self
            .local_ip
            .lock()
            .clone()
            .unwrap_or(Ipv4Address::new(0, 0, 0, 0));
        if dest_ip.0[0] == 127 && local_ip.0 == [0, 0, 0, 0] {
            local_ip = Ipv4Address::new(127, 0, 0, 1);
            *self.local_ip.lock() = Some(local_ip);
        }

        header.set_data_offset(TCP_HEADER_SIZE + options.len());
        let build_profile = net_profile::begin(net_profile::Stage::TcpTxBuild, data.len(), 0);
        let total_len = header.data_offset() + data.len();
        header.window_size = self.wire_receive_window(header.flags() & tcp_flags::SYN != 0);

        // Calculate checksum
        header.checksum =
            header.calculate_checksum_with_options(local_ip.0, dest_ip.0, options, data);

        // Serialize header
        let header_bytes = header.to_array();

        // ACK/SYN/FIN segments fit in the maximum TCP header. Keep control
        // traffic off the heap; data segments retain their owned storage.
        let mut control_segment = [0u8; 60];
        let mut data_segment = if data.is_empty() {
            None
        } else {
            let mut packet = crate::network::packet::PacketBuffer::from_slice(
                data,
                crate::network::packet::IPV4_ETHERNET_HEADROOM + header.data_offset(),
            )?;
            packet.prepend(options)?;
            packet.prepend(&header_bytes)?;
            Some(packet)
        };
        let segment: &[u8] = if let Some(packet) = data_segment.as_ref() {
            packet.as_slice()
        } else {
            control_segment[..TCP_HEADER_SIZE].copy_from_slice(&header_bytes);
            control_segment[TCP_HEADER_SIZE..total_len].copy_from_slice(options);
            &control_segment[..total_len]
        };
        drop(build_profile);

        if dest_ip.0[0] == 127 {
            self.bytes_sent.add(segment.len() as u64);

            if update_seq {
                let mut advance = data.len() as u32;
                let flags = header.flags();
                if (flags & tcp_flags::SYN) != 0 {
                    advance = advance.wrapping_add(1);
                }
                if (flags & tcp_flags::FIN) != 0 {
                    advance = advance.wrapping_add(1);
                }
                if advance != 0 {
                    self.send_seq.fetch_add(advance, Ordering::SeqCst);
                }
            }

            if !is_retransmit {
                let flags = header.flags();
                let has_data = !data.is_empty();
                let is_syn = (flags & tcp_flags::SYN) != 0;
                let is_fin = (flags & tcp_flags::FIN) != 0;

                if has_data || is_syn || is_fin {
                    let seq = header.seq_number;
                    self.add_unacked_segment(seq, options.to_vec(), data.to_vec(), flags);
                }
            }

            if let Some(tcp_layer) = self.tcp_layer.upgrade() {
                self.record_advertised_recv_window(&header);
                let _ = tcp_layer.receive_packet(local_ip, dest_ip, segment);
            }
            return Ok(());
        }

        // Create IP context
        let mut ip_context = LayerContext::new();
        ip_context.set("ip_dst", &dest_ip.0);
        ip_context.set("ip_src", &local_ip.0);
        ip_context.set("ip_protocol", &[6]); // TCP protocol
        let ip_layer = self.network().and_then(|manager| manager.get_layer("ip"));
        if let Some(ipv4) = ip_layer.as_ref().and_then(|layer| {
            layer
                .as_any()
                .downcast_ref::<crate::network::ipv4::Ipv4Layer>()
        }) && let Some(interface) = ipv4.interface_for_address(local_ip)
        {
            ip_context.set("interface", interface.as_bytes());
        }

        // Send through IP layer
        let ip_layer = ip_layer.ok_or(SocketError::NoRoute)?;
        let segment_len = segment.len();
        let ip_profile = net_profile::begin(net_profile::Stage::TcpTxIp, segment_len, 0);
        let result = if let Some(packet) = data_segment.take() {
            ip_layer.send_owned(packet, &ip_context, &[])
        } else {
            ip_layer.send(&control_segment[..total_len], &ip_context, &[])
        };
        drop(ip_profile);
        match result {
            Ok(()) | Err(SocketError::WouldBlock) => {}
            Err(err) => return Err(err),
        }

        self.record_advertised_recv_window(&header);

        self.bytes_sent.add(segment_len as u64);

        if update_seq {
            let mut advance = data.len() as u32;
            let flags = header.flags();
            if (flags & tcp_flags::SYN) != 0 {
                advance = advance.wrapping_add(1);
            }
            if (flags & tcp_flags::FIN) != 0 {
                advance = advance.wrapping_add(1);
            }
            if advance != 0 {
                self.send_seq.fetch_add(advance, Ordering::SeqCst);
            }
        }

        // Track segment for retransmission (only for new transmissions with data or SYN/FIN)
        if !is_retransmit {
            let flags = header.flags();
            let has_data = !data.is_empty();
            let is_syn = (flags & tcp_flags::SYN) != 0;
            let is_fin = (flags & tcp_flags::FIN) != 0;

            if has_data || is_syn || is_fin {
                let seq = header.seq_number;
                self.add_unacked_segment(seq, options.to_vec(), data.to_vec(), flags);
            }
        }

        Ok(())
    }

    fn send_payload_segments(
        &self,
        dest_ip: Ipv4Address,
        dest_port: u16,
        data: &[u8],
    ) -> Result<usize, SocketError> {
        let local_port = self.local_port.load(Ordering::SeqCst);
        let mut sent = 0;
        let peer_mss = self.effective_peer_mss();

        while sent < data.len() {
            let slots = self.unacked_segments.lock().len() < MAX_UNACKED_SEGMENTS;
            let count = if slots {
                (data.len() - sent)
                    .min(peer_mss)
                    .min(self.peer_send_credit())
            } else {
                0
            };
            if count == 0 {
                break;
            }
            let chunk = &data[sent..sent + count];
            let mut header = TcpHeader::new(local_port, dest_port);
            header.seq_number = self.send_seq.load(Ordering::SeqCst);
            header.ack_number = self.recv_ack.load(Ordering::SeqCst);
            let is_last = sent + count == data.len();
            header.set_flags(tcp_flags::ACK | if is_last { tcp_flags::PSH } else { 0 });
            let sequence = TX_READY_SEQUENCE.load(Ordering::Acquire);
            match self.send_segment(dest_ip, header, chunk, true, false) {
                Ok(()) => sent += count,
                Err(SocketError::TransmitBusy) => {
                    self.register_driver_backpressure(sequence);
                    break;
                }
                Err(err) if sent == 0 => return Err(err),
                Err(_) => break,
            }
        }
        if sent == 0 {
            Err(SocketError::WouldBlock)
        } else {
            Ok(sent)
        }
    }

    fn register_driver_backpressure(&self, sequence: usize) {
        {
            let mut list = TX_WAITERS.lock();
            if !self.driver_tx_blocked.swap(true, Ordering::AcqRel) {
                list.retain(|weak| weak.strong_count() != 0);
                list.push(self.self_weak.clone());
            }
            TX_WAITERS_PENDING.store(true, Ordering::Release);
        }
        // Capacity may have returned between rejection and registration.
        if TX_READY_SEQUENCE.load(Ordering::Acquire) != sequence {
            notify_transmit_available();
        }
    }
    fn remove_unsent_buffer_tail(&self, unsent: usize) {
        if unsent == 0 {
            return;
        }
        let mut send_buf = self.send_buffer.lock();
        let retained = send_buf.len().saturating_sub(unsent);
        send_buf.truncate(retained);
    }

    /// Send data through socket
    pub fn send_data(&self, data: &[u8]) -> Result<usize, SocketError> {
        if !tcp_send_side_open(self.get_state()) {
            return Err(SocketError::NotConnected);
        }

        if let Some(len) = self.deliver_loopback_data(data)? {
            return Ok(len);
        }
        if data.is_empty() {
            return Ok(0);
        }

        let dest_ip = self
            .remote_ip
            .lock()
            .clone()
            .ok_or(SocketError::NotConnected)?;
        let dest_port = self.remote_port.load(Ordering::SeqCst);

        let _transmit_guard = self.transmit_lock.lock();

        let count = data.len().min(self.writable_capacity());
        if count == 0 {
            self.schedule_persist_timer();
            return Err(SocketError::WouldBlock);
        }
        let data = &data[..count];
        let mut send_buf = self.send_buffer.lock();
        send_buf.extend(data);
        drop(send_buf);

        let sent = match self.send_payload_segments(dest_ip, dest_port, data) {
            Ok(sent) => sent,
            Err(err) => {
                self.remove_unsent_buffer_tail(data.len());
                return Err(err);
            }
        };
        self.remove_unsent_buffer_tail(data.len() - sent);
        Ok(sent)
    }

    /// Blocking send - waits for buffer space
    pub fn send_blocking(
        &self,
        data: &[u8],
        task_id: usize,
        trapframe: &mut crate::arch::Trapframe,
    ) -> Result<usize, SocketError> {
        let nonblocking = !self.blocking_mode.load(Ordering::SeqCst);
        let deadline = self
            .write_timeout_ns()
            .map(|timeout| crate::timer::get_time_ns().saturating_add(timeout));
        loop {
            match self.send_data(data) {
                Err(SocketError::WouldBlock) if !nonblocking => {}
                result => return result,
            }
            let waker = self
                .send_waker
                .lock()
                .get_or_insert_with(|| Arc::new(crate::sync::Waker::new_interruptible("tcp_send")))
                .clone();
            if self.writable_capacity() > 0 || !tcp_send_side_open(self.get_state()) {
                continue;
            }
            let remaining = deadline.map(|end| end.saturating_sub(crate::timer::get_time_ns()));
            if remaining == Some(0) {
                return Err(SocketError::TimedOut);
            }
            match waker.wait_with_condition(task_id, trapframe, remaining, 0, || {
                self.writable_capacity() > 0 || !tcp_send_side_open(self.get_state())
            }) {
                WaitResult::Woken => {}
                WaitResult::TimedOut => return Err(SocketError::TimedOut),
                WaitResult::Interrupted => return Err(SocketError::Interrupted),
            }
        }
    }

    /// Receive data from socket
    pub fn recv_data(&self, buffer: &mut [u8]) -> Result<usize, SocketError> {
        let (len, send_window_update) = {
            let mut recv_buf = self.recv_buffer.lock();
            let len = buffer.len().min(recv_buf.len());

            let drain_profile = net_profile::begin(net_profile::Stage::TcpDrain, len, 0);
            drain_recv_buffer(&mut recv_buf, buffer, len);
            drop(drain_profile);

            let send_window_update = self.update_recv_window_after_drain(recv_buf.len());
            (len, send_window_update)
        };

        if len > 0 {
            if let Some(peer) = self.loopback_peer.lock().upgrade() {
                peer.notify_write_waiters();
            }
            if send_window_update {
                self.send_window_update_ack();
            }
            return Ok(len);
        }

        match self.get_state() {
            state if tcp_receive_side_open(state) => Err(SocketError::WouldBlock),
            state if tcp_receive_side_eof(state) => Ok(0),
            _ => Err(SocketError::NotConnected),
        }
    }

    fn finish_in_order_fin(&self, src_ip: Ipv4Address, header: TcpHeader, fin_ack: u32) {
        self.recv_seq.store(fin_ack, Ordering::SeqCst);
        self.recv_ack.store(fin_ack, Ordering::SeqCst);
        self.send_ack(src_ip, header.src_port, fin_ack);
        let current_state = self.get_state();
        let local_fin_acknowledged = (header.flags() & tcp_flags::ACK) != 0
            && is_seq_acknowledged(self.send_seq.load(Ordering::SeqCst), header.ack_number);
        let next_state = state_after_peer_fin(current_state, local_fin_acknowledged);
        if next_state != current_state {
            self.set_state(next_state);
        }
        if let Some(waker) = self.recv_waker.lock().as_ref() {
            waker.wake_all();
        }
    }

    /// Blocking receive - waits for data to be available
    pub fn recv_blocking(
        &self,
        buffer: &mut [u8],
        task_id: usize,
        trapframe: &mut crate::arch::Trapframe,
    ) -> Result<usize, SocketError> {
        let nonblocking = !self.blocking_mode.load(Ordering::SeqCst);
        let deadline = self
            .read_timeout_ns()
            .map(|timeout| crate::timer::get_time_ns().saturating_add(timeout));

        loop {
            {
                let mut recv_buf = self.recv_buffer.lock();
                let len = buffer.len().min(recv_buf.len());

                if len > 0 {
                    let drain_profile = net_profile::begin(net_profile::Stage::TcpDrain, len, 0);
                    drain_recv_buffer(&mut recv_buf, buffer, len);
                    drop(drain_profile);

                    let send_window_update = self.update_recv_window_after_drain(recv_buf.len());
                    drop(recv_buf);
                    if let Some(peer) = self.loopback_peer.lock().upgrade() {
                        peer.notify_write_waiters();
                    }
                    if send_window_update {
                        self.send_window_update_ack();
                    }
                    return Ok(len);
                }
            }

            let state = self.get_state();
            if tcp_receive_side_eof(state) {
                return Ok(0);
            }
            if !tcp_receive_side_open(state) {
                return Err(SocketError::NotConnected);
            }

            if nonblocking {
                return Err(SocketError::WouldBlock);
            }

            {
                let waker = {
                    let mut waker_lock = self.recv_waker.lock();
                    waker_lock
                        .get_or_insert_with(|| {
                            Arc::new(crate::sync::Waker::new_interruptible("tcp_recv"))
                        })
                        .clone()
                };
                let state = self.get_state();
                if tcp_receive_side_eof(state) {
                    return Ok(0);
                }
                if !tcp_receive_side_open(state) {
                    return Err(SocketError::NotConnected);
                }
                if !self.recv_buffer.lock().is_empty() {
                    continue;
                }
                let remaining = deadline.map(|end| end.saturating_sub(crate::timer::get_time_ns()));
                if remaining == Some(0) {
                    return Err(SocketError::TimedOut);
                }
                match waker.wait_with_timeout_result(task_id, trapframe, remaining) {
                    WaitResult::Woken => {}
                    WaitResult::TimedOut => return Err(SocketError::TimedOut),
                    WaitResult::Interrupted => return Err(SocketError::Interrupted),
                }
            }
        }
    }

    // ===================================================================
    // RTO (Retransmission Timeout) - RFC 6298
    // ===================================================================

    /// Read the completed timeout estimate; native 64-bit targets do not lock.
    fn get_rto_ns(&self) -> u64 {
        self.timing.timeout_ns()
    }

    fn start_rtt_measurement(&self, seq: u32) {
        self.timing
            .start_measurement(seq, crate::timer::get_time_ns());
    }

    fn stop_rtt_measurement(&self, ack_seq: u32) {
        if self
            .timing
            .acknowledge(ack_seq, crate::timer::get_time_ns())
        {
            self.retrans_count.store(0, Ordering::SeqCst);
        }
    }

    fn backoff_rto(&self) {
        self.timing.backoff();
        let _ = self
            .retrans_count
            .fetch_update(Ordering::SeqCst, Ordering::Relaxed, |count| {
                Some(count.saturating_add(1))
            });
    }

    /// Handle retransmission timeout
    fn handle_retrans_timeout(&self, seq: u32) {
        // Check if socket is still in a valid state for retransmission
        let state = self.get_state();
        match state {
            TcpState::Closed | TcpState::Listen | TcpState::TimeWait => return,
            _ => {}
        }

        if tcp_send_side_open(state) && self.peer_window.lock().bytes == 0 {
            self.cancel_retrans_timer();
            self.schedule_persist_timer();
            return;
        }

        let retransmit = {
            let unacked = self.unacked_segments.lock();
            let Some(seg) = unacked.front().cloned() else {
                return;
            };
            if seg.seq != seq {
                return;
            }

            if seg.tx_count >= Self::MAX_SEGMENT_TRANSMISSIONS {
                self.set_pending_error(SocketError::TimedOut);
                self.set_state(TcpState::Closed);
                if let Some(waker) = self.send_waker.lock().as_ref() {
                    waker.wake_all();
                }
                if let Some(waker) = self.recv_waker.lock().as_ref() {
                    waker.wake_all();
                }
                return;
            }

            self.backoff_rto();

            let Some(dest_ip) = self.remote_ip.lock().clone() else {
                return;
            };
            let dest_port = self.remote_port.load(Ordering::SeqCst);
            let local_port = self.local_port.load(Ordering::SeqCst);

            let mut header = TcpHeader::new(local_port, dest_port);
            header.seq_number = seg.seq;
            header.ack_number = self.recv_ack.load(Ordering::SeqCst);
            header.set_flags(seg.flags);

            (seg, dest_ip, header)
        };

        let _ = self.send_segment_with_options(
            retransmit.1,
            retransmit.2,
            &retransmit.0.options,
            &retransmit.0.data,
            false,
            true,
        );

        let rearm_seq = {
            let mut unacked = self.unacked_segments.lock();
            let Some(current_head) = unacked.front_mut() else {
                return;
            };
            if current_head.seq != retransmit.0.seq {
                return;
            }
            current_head.tx_count = current_head.tx_count.saturating_add(1);
            current_head.last_tx_time = crate::timer::get_time_ns();
            Some(current_head.seq)
        };

        if let Some(seq) = rearm_seq {
            self.schedule_retrans_timer(seq);
        }
    }

    /// Schedule the retransmission timer if `seq` is still the unacknowledged head.
    fn schedule_retrans_timer(&self, seq: u32) {
        let previous = {
            let unacked = self.unacked_segments.lock();
            let Some(head) = unacked.front() else {
                return;
            };
            if !retransmission_request_matches_head(seq, Some(head.seq)) {
                return;
            }

            let expires = retransmission_deadline_ns(head.last_tx_time, self.get_rto_ns());
            let timer: Arc<dyn crate::timer::TimerHandler> = Arc::new(RetransTimer {
                socket: self.self_weak.clone(),
                seq,
            });
            let handle =
                crate::timer::add_timer(expires, crate::timer::TimerPrecision::Normal, &timer, 0);
            self.retrans_timer.lock().replace(ActiveRetransTimer {
                handle,
                handler: timer,
            })
        };

        if let Some(previous) = previous {
            crate::timer::cancel_timer(previous.handle);
        }
    }

    /// Cancel retransmission timer
    fn cancel_retrans_timer(&self) {
        let active = {
            let mut timer_lock = self.retrans_timer.lock();
            timer_lock.take()
        };

        if let Some(active) = active {
            crate::timer::cancel_timer(active.handle);
        }
    }

    /// Clear the retained callback only when this timer owns the active slot.
    fn take_active_retrans_timer(&self, handler: &Arc<dyn crate::timer::TimerHandler>) -> bool {
        let active = {
            let mut timer_lock = self.retrans_timer.lock();
            if timer_lock
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(&active.handler, handler))
            {
                timer_lock.take()
            } else {
                None
            }
        };
        active.is_some()
    }

    /// Add segment to unacked list and schedule retransmission
    fn add_unacked_segment(&self, seq: u32, options: Vec<u8>, data: Vec<u8>, flags: u8) {
        // Check unacked segment limit to prevent memory exhaustion
        let mut unacked = self.unacked_segments.lock();
        let previous_head = unacked.front().map(|segment| segment.seq);
        if unacked.len() >= MAX_UNACKED_SEGMENTS {
            // Remove oldest segment if limit reached
            let _ = unacked.pop_front();
        }

        let segment = UnackedSegment {
            seq,
            data,
            options,
            flags,
            tx_count: 1,
            last_tx_time: crate::timer::get_time_ns(),
        };

        unacked.push_back(segment);
        let next_head = unacked.front().map(|segment| segment.seq);
        drop(unacked);

        if retransmission_head_changed(previous_head, next_head) {
            if let Some(seq) = next_head {
                self.schedule_retrans_timer(seq);
            } else {
                self.cancel_retrans_timer();
            }
        }

        // Start RTT measurement if not already timing
        self.start_rtt_measurement(seq);
    }

    /// Remove acknowledged segments from unacked list
    fn remove_acked_segments(&self, ack_seq: u32) {
        let mut unacked = self.unacked_segments.lock();
        let previous_head = unacked.front().map(|segment| segment.seq);
        // ACKs are cumulative and the queue is ordered. Only a fully
        // acknowledged front segment can be retired, so never rescan the
        // entire outstanding window for each incoming ACK.
        while let Some(segment) = unacked.front() {
            let segment_end = segment.seq.wrapping_add(segment.data.len() as u32);
            if !is_seq_acknowledged(segment_end, ack_seq) {
                break;
            }
            unacked.pop_front();
        }

        let next_head = unacked.front().map(|segment| segment.seq);
        drop(unacked);

        if retransmission_head_changed(previous_head, next_head) {
            if let Some(seq) = next_head {
                self.schedule_retrans_timer(seq);
            } else {
                self.cancel_retrans_timer();
            }
        }
    }
}

#[inline]
fn retransmission_head_changed(previous_head: Option<u32>, next_head: Option<u32>) -> bool {
    previous_head != next_head
}

#[inline]
fn retransmission_request_matches_head(requested_seq: u32, head_seq: Option<u32>) -> bool {
    head_seq == Some(requested_seq)
}

#[inline]
fn retransmission_deadline_ns(last_tx_time: u64, rto_ns: u64) -> u64 {
    last_tx_time.saturating_add(rto_ns)
}

#[inline]
fn backed_off_retransmission_timeout_ns(current_rto_ns: u64) -> u64 {
    current_rto_ns.saturating_mul(2).min(TcpSocket::MAX_RTO_NS)
}

/// Check if a sequence number is acknowledged by an ACK number
/// Handles sequence number wraparound
fn is_seq_acknowledged(seq: u32, ack: u32) -> bool {
    // Standard TCP sequence number comparison
    // Returns true if ack acknowledges seq
    seq_before_or_equal(seq, ack)
}

/// Return true if sequence number `a` is before or equal to `b`.
fn seq_before_or_equal(a: u32, b: u32) -> bool {
    a == b || seq_before(a, b)
}

/// Return true if sequence number `a` is before `b`.
fn seq_before(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) > (1u32 << 31)
}

/// Return true if sequence number `a` is after `b`.
fn seq_after(a: u32, b: u32) -> bool {
    seq_before(b, a)
}

fn should_log_tcp_https(src_port: u16, dst_port: u16) -> bool {
    LOG_TCP_HTTPS && (src_port == 443 || dst_port == 443)
}

impl SocketObject for TcpSocket {
    fn socket_type(&self) -> crate::network::socket::SocketType {
        crate::network::socket::SocketType::Stream
    }

    fn socket_domain(&self) -> crate::network::socket::SocketDomain {
        crate::network::socket::SocketDomain::Inet4
    }

    fn socket_protocol(&self) -> crate::network::socket::SocketProtocol {
        crate::network::socket::SocketProtocol::Tcp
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
        flags: u32,
    ) -> Result<usize, SocketError> {
        // TCP always sends to its connected peer. Linux send() uses sendto
        // with a null destination, represented here by Unspecified. An
        // explicit destination must not retarget an established connection.
        let _ = (address, flags);
        self.send_data(data)
    }

    fn recvfrom(
        &self,
        buffer: &mut [u8],
        flags: u32,
    ) -> Result<(usize, SocketAddress), SocketError> {
        let _ = flags;

        let len = self.recv_data(buffer)?;
        let remote_ip = self
            .remote_ip
            .lock()
            .clone()
            .unwrap_or(Ipv4Address::new(0, 0, 0, 0));
        let addr = SocketAddress::Inet(Inet4SocketAddress::new(
            remote_ip.0,
            self.remote_port.load(Ordering::SeqCst),
        ));

        Ok((len, addr))
    }
}

impl crate::object::capability::ControlOps for TcpSocket {
    fn control(&self, command: u32, arg: usize) -> Result<i32, &'static str> {
        match command {
            crate::network::socket::socket_ctl::SCTL_SOCKET_SET_NONBLOCK => {
                crate::object::capability::selectable::Selectable::set_nonblocking(self, arg != 0);
                Ok(0)
            }
            crate::network::socket::socket_ctl::SCTL_SOCKET_GET_NONBLOCK => Ok(
                if crate::object::capability::selectable::Selectable::is_nonblocking(self) {
                    1
                } else {
                    0
                },
            ),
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
                Ok(self.read_timeout_ms.load(Ordering::SeqCst) as i32)
            }
            crate::network::socket::socket_ctl::SCTL_SOCKET_GET_WRITE_TIMEOUT_MS => {
                Ok(self.write_timeout_ms.load(Ordering::SeqCst) as i32)
            }
            _ => Err("Unsupported socket control command"),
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

impl SocketControl for TcpSocket {
    fn bind(&self, address: &SocketAddress) -> Result<(), SocketError> {
        match address {
            SocketAddress::Inet(inet) => {
                let port = if inet.port == 0 {
                    self.allocate_ephemeral_port()
                } else {
                    inet.port
                };
                if inet.port != 0 && self.port_in_use(Ipv4Address::from_bytes(inet.addr), port) {
                    return Err(SocketError::AddressInUse);
                }

                self.register_local_port(port)?;
                *self.local_ip.lock() = Some(Ipv4Address::from_bytes(inet.addr));
                self.local_port.store(port, Ordering::SeqCst);
                Ok(())
            }
            _ => Err(SocketError::InvalidAddress),
        }
    }

    fn listen(&self, backlog: usize) -> Result<(), SocketError> {
        if self.local_port.load(Ordering::SeqCst) == 0 {
            return Err(SocketError::InvalidOperation);
        }

        // Set backlog limit (clamp to reasonable range)
        let max_backlog = backlog.max(1).min(128);
        self.max_backlog.store(max_backlog, Ordering::SeqCst);

        {
            let mut waker_lock = self.accept_waker.lock();
            waker_lock.get_or_insert_with(|| {
                Arc::new(crate::sync::Waker::new_interruptible("tcp_accept"))
            });
        }

        self.set_state(TcpState::Listen);
        Ok(())
    }

    fn connect(&self, address: &SocketAddress) -> Result<(), SocketError> {
        crate::shield::authorization::connect(crate::shield::authorization::Target::Internet)?;
        match address {
            SocketAddress::Inet(inet) => {
                self.clear_pending_error();
                let addr = Ipv4Address::from_bytes(inet.addr);
                let port = inet.port;
                *self.remote_ip.lock() = Some(addr);
                self.remote_port.store(port, Ordering::SeqCst);

                let local_port = self.local_port.load(Ordering::SeqCst);
                if local_port == 0 {
                    let port = self.allocate_ephemeral_port();
                    self.register_local_port(port)?;
                    self.local_port.store(port, Ordering::SeqCst);
                }

                if addr.0[0] == 127 {
                    let mut local_ip = self.local_ip.lock();
                    if local_ip.as_ref().is_none_or(|ip| ip.0 == [0, 0, 0, 0]) {
                        *local_ip = Some(Ipv4Address::new(127, 0, 0, 1));
                    }
                } else {
                    self.ensure_local_ip_for_destination(addr);
                }

                if self.try_loopback_connect(addr, port)? {
                    return Ok(());
                }

                // Start 3-way handshake
                self.send_syn(addr, port);

                if !self.blocking_mode.load(Ordering::SeqCst) {
                    return Err(SocketError::WouldBlock);
                }

                let task = crate::task::mytask().ok_or(SocketError::InvalidOperation)?;
                loop {
                    match self.get_state() {
                        TcpState::Established => return Ok(()),
                        TcpState::Closed => {
                            return Err(self
                                .take_deferred_error()
                                .unwrap_or(SocketError::ConnectionRefused));
                        }
                        TcpState::SynSent => {
                            let waker = {
                                let mut waker_lock = self.send_waker.lock();
                                waker_lock
                                    .get_or_insert_with(|| {
                                        Arc::new(crate::sync::Waker::new_interruptible(
                                            "tcp_connect",
                                        ))
                                    })
                                    .clone()
                            };
                            match self.get_state() {
                                TcpState::Established => return Ok(()),
                                TcpState::Closed => {
                                    return Err(self
                                        .take_deferred_error()
                                        .unwrap_or(SocketError::ConnectionRefused));
                                }
                                TcpState::SynSent => {}
                                _ => return Err(SocketError::InvalidOperation),
                            }
                            if waker.wait_result(task.get_id(), task.get_trapframe())
                                == WaitResult::Interrupted
                            {
                                return Err(SocketError::Interrupted);
                            }
                        }
                        _ => return Err(SocketError::InvalidOperation),
                    }
                }
            }
            _ => Err(SocketError::InvalidAddress),
        }
    }

    fn accept(&self) -> Result<Arc<dyn SocketObject>, SocketError> {
        if self.get_state() != TcpState::Listen {
            return Err(SocketError::NotListening);
        }

        let mut pending = self.pending_accept.lock();
        pending
            .pop_front()
            .map(|socket| socket as Arc<dyn SocketObject>)
            .ok_or(SocketError::WouldBlock)
    }

    fn getpeername(&self) -> Result<SocketAddress, SocketError> {
        let ip = self
            .remote_ip
            .lock()
            .clone()
            .ok_or(SocketError::NotConnected)?;
        let port = self.remote_port.load(Ordering::SeqCst);
        Ok(SocketAddress::Inet(Inet4SocketAddress::new(ip.0, port)))
    }

    fn getsockname(&self) -> Result<SocketAddress, SocketError> {
        let ip = self
            .local_ip
            .lock()
            .clone()
            .ok_or(SocketError::InvalidAddress)?;
        let port = self.local_port.load(Ordering::SeqCst);
        Ok(SocketAddress::Inet(Inet4SocketAddress::new(ip.0, port)))
    }

    fn shutdown(&self, how: crate::network::socket::ShutdownHow) -> Result<(), SocketError> {
        if self.loopback_peer.lock().upgrade().is_some() {
            self.set_state(TcpState::Closed);
            if let Some(waker) = self.recv_waker.lock().as_ref() {
                waker.wake_all();
            }
            if let Some(waker) = self.send_waker.lock().as_ref() {
                waker.wake_all();
            }
            return Ok(());
        }

        match how {
            crate::network::socket::ShutdownHow::Write
            | crate::network::socket::ShutdownHow::Both => {
                if tcp_send_side_open(self.get_state()) {
                    self.send_fin();
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn is_connected(&self) -> bool {
        tcp_connection_present(self.get_state())
    }

    fn state(&self) -> SocketState {
        match self.get_state() {
            TcpState::Closed => SocketState::Unconnected,
            TcpState::Listen => SocketState::Listening,
            TcpState::SynSent => SocketState::Connecting,
            state if tcp_connection_present(state) => SocketState::Connected,
            _ => SocketState::Unconnected,
        }
    }

    fn has_pending_error(&self) -> bool {
        self.has_deferred_error()
    }

    fn take_pending_error(&self) -> Option<SocketError> {
        self.take_deferred_error()
    }
}

impl crate::ipc::StreamIpcOps for TcpSocket {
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
        alloc::format!("TCP socket")
    }
}

impl crate::object::capability::StreamOps for TcpSocket {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, crate::object::capability::StreamError> {
        use crate::object::capability::selectable::Selectable;

        if Selectable::is_nonblocking(self) {
            return self.recv_data(buffer).map_err(|err| match err {
                SocketError::WouldBlock => crate::object::capability::StreamError::WouldBlock,
                SocketError::TimedOut => crate::object::capability::StreamError::TimedOut,
                SocketError::Interrupted => crate::object::capability::StreamError::Interrupted,
                SocketError::NotConnected => crate::object::capability::StreamError::BrokenPipe,
                _ => crate::object::capability::StreamError::Other("tcp recv error".into()),
            });
        }

        let task = match crate::task::mytask() {
            Some(task) => task,
            None => {
                return Err(crate::object::capability::StreamError::Other(
                    "tcp recv: no task".into(),
                ));
            }
        };

        self.recv_blocking(buffer, task.get_id(), task.get_trapframe())
            .map_err(|err| match err {
                SocketError::WouldBlock => crate::object::capability::StreamError::WouldBlock,
                SocketError::TimedOut => crate::object::capability::StreamError::TimedOut,
                SocketError::Interrupted => crate::object::capability::StreamError::Interrupted,
                SocketError::NotConnected => crate::object::capability::StreamError::BrokenPipe,
                _ => crate::object::capability::StreamError::Other("tcp recv error".into()),
            })
    }

    fn write(&self, data: &[u8]) -> Result<usize, crate::object::capability::StreamError> {
        use crate::object::capability::selectable::Selectable;

        if Selectable::is_nonblocking(self) {
            return self.send_data(data).map_err(|err| match err {
                SocketError::WouldBlock => crate::object::capability::StreamError::WouldBlock,
                SocketError::TimedOut => crate::object::capability::StreamError::TimedOut,
                SocketError::Interrupted => crate::object::capability::StreamError::Interrupted,
                SocketError::NotConnected => crate::object::capability::StreamError::BrokenPipe,
                _ => crate::object::capability::StreamError::Other("tcp send error".into()),
            });
        }

        let task = match crate::task::mytask() {
            Some(task) => task,
            None => {
                return Err(crate::object::capability::StreamError::Other(
                    "tcp send: no task".into(),
                ));
            }
        };

        self.send_blocking(data, task.get_id(), task.get_trapframe())
            .map_err(|err| match err {
                SocketError::WouldBlock => crate::object::capability::StreamError::WouldBlock,
                SocketError::TimedOut => crate::object::capability::StreamError::TimedOut,
                SocketError::Interrupted => crate::object::capability::StreamError::Interrupted,
                SocketError::NotConnected => crate::object::capability::StreamError::BrokenPipe,
                _ => crate::object::capability::StreamError::Other("tcp send error".into()),
            })
    }
}

impl crate::object::capability::Selectable for TcpSocket {
    fn current_ready(
        &self,
        interest: crate::object::capability::selectable::ReadyInterest,
    ) -> crate::object::capability::selectable::ReadySet {
        let mut ready = crate::object::capability::selectable::ReadySet::none();
        let has_pending_error = self.has_deferred_error();

        if interest.read {
            let state = self.get_state();
            ready.read = if state == TcpState::Listen {
                has_pending_error || !self.pending_accept.lock().is_empty()
            } else {
                let recv_buf = self.recv_buffer.lock();
                let has_data = !recv_buf.is_empty();
                drop(recv_buf);
                has_pending_error || has_data || tcp_receive_side_eof(state)
            };
        }

        if interest.write {
            ready.write = has_pending_error || self.writable_capacity() > 0;
            if !ready.write {
                self.schedule_persist_timer();
            }
        }

        if interest.except {
            ready.except = has_pending_error;
        }

        ready
    }

    fn subscribe_readiness(
        &self,
        interest: crate::object::capability::selectable::ReadyInterest,
        waiter: &Arc<crate::sync::Waker>,
    ) -> Option<Vec<crate::sync::readiness::ReadinessRegistration>> {
        let mut registrations = Vec::new();
        // Deferred errors are published through the receive/accept source and
        // are also visible as exceptional readiness.
        if interest.read || interest.except {
            // epoll registrations persist when an unconnected socket starts
            // listening. Keep both read sources subscribed across that change.
            for source in [&self.accept_waker, &self.recv_waker] {
                let waker = source
                    .lock()
                    .get_or_insert_with(|| {
                        Arc::new(crate::sync::Waker::new_interruptible("tcp_readiness"))
                    })
                    .clone();
                registrations.push(waker.subscribe_readiness(waiter));
            }
        }
        if interest.write {
            let waker = self
                .send_waker
                .lock()
                .get_or_insert_with(|| Arc::new(crate::sync::Waker::new_interruptible("tcp_send")))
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
        let task_id = {
            use crate::arch::get_cpu;
            let cpu_id = get_cpu().get_cpuid();
            current_task_id(cpu_id).unwrap_or(0)
        };
        let deadline =
            timeout_ns.map(|duration_ns| crate::timer::get_time_ns().saturating_add(duration_ns));

        loop {
            let current = self.current_ready(interest);
            if (interest.read && current.read) || (interest.write && current.write) {
                return crate::object::capability::selectable::SelectWaitOutcome::Ready;
            }

            let remaining = match deadline {
                Some(deadline) => {
                    let now = crate::timer::get_time_ns();
                    if now >= deadline {
                        return crate::object::capability::selectable::SelectWaitOutcome::TimedOut;
                    }
                    Some(deadline - now)
                }
                None => None,
            };

            if matches!(remaining, Some(0)) {
                return crate::object::capability::selectable::SelectWaitOutcome::TimedOut;
            }

            let outcome = if interest.read {
                let waker = if self.get_state() == TcpState::Listen {
                    let mut waker_lock = self.accept_waker.lock();
                    waker_lock
                        .get_or_insert_with(|| {
                            Arc::new(crate::sync::Waker::new_interruptible("tcp_accept"))
                        })
                        .clone()
                } else {
                    let mut waker_lock = self.recv_waker.lock();
                    waker_lock
                        .get_or_insert_with(|| {
                            Arc::new(crate::sync::Waker::new_interruptible("tcp_recv"))
                        })
                        .clone()
                };
                let current = self.current_ready(interest);
                if (interest.read && current.read) || (interest.write && current.write) {
                    return crate::object::capability::selectable::SelectWaitOutcome::Ready;
                }
                waker.wait_with_condition(task_id, trapframe, remaining, 0, || {
                    let ready = self.current_ready(interest);
                    ready.read || ready.write || ready.except
                })
            } else if interest.write {
                let waker = {
                    let mut waker_lock = self.send_waker.lock();
                    waker_lock
                        .get_or_insert_with(|| {
                            Arc::new(crate::sync::Waker::new_interruptible("tcp_send"))
                        })
                        .clone()
                };
                let current = self.current_ready(interest);
                if (interest.read && current.read) || (interest.write && current.write) {
                    return crate::object::capability::selectable::SelectWaitOutcome::Ready;
                }
                waker.wait_with_condition(task_id, trapframe, remaining, 0, || {
                    let ready = self.current_ready(interest);
                    ready.read || ready.write || ready.except
                })
            } else {
                // No read/write readiness source to sleep on. Let the caller
                // rescan or handle pending process control.
                return crate::object::capability::selectable::SelectWaitOutcome::Ready;
            };

            if outcome == crate::sync::waker::WaitResult::Interrupted {
                return crate::object::capability::selectable::SelectWaitOutcome::Interrupted;
            }
            if outcome == crate::sync::waker::WaitResult::TimedOut {
                let after = self.current_ready(interest);
                if !((interest.read && after.read) || (interest.write && after.write)) {
                    return crate::object::capability::selectable::SelectWaitOutcome::TimedOut;
                }
            }
        }
    }

    fn set_nonblocking(&self, enabled: bool) {
        self.blocking_mode.store(!enabled, Ordering::SeqCst);
    }

    fn is_nonblocking(&self) -> bool {
        !self.blocking_mode.load(Ordering::SeqCst)
    }
}

impl crate::object::capability::CloneOps for TcpSocket {
    fn custom_clone(&self) -> crate::object::KernelObject {
        crate::object::KernelObject::from_socket_object(TcpSocket::new(self.tcp_layer.clone()))
    }
}

impl Drop for TcpSocket {
    fn drop(&mut self) {
        // Cancel any pending retransmission timers
        self.cancel_retrans_timer();
        self.cancel_persist_timer();

        // Send FIN if connection is still open
        let state = self.get_state();
        match state {
            TcpState::Established
            | TcpState::SynReceived
            | TcpState::SynSent
            | TcpState::CloseWait => {
                if self.loopback_peer.lock().upgrade().is_none() && self.remote_ip.lock().is_some()
                {
                    self.send_fin();
                }
            }
            _ => {}
        }

        // Unregister this socket from TcpLayer (not all sockets on this port)
        if let Some(layer) = self.tcp_layer.upgrade() {
            let port = self.local_port.load(Ordering::SeqCst);
            if port != 0 {
                layer.unregister_socket(port, &self.self_weak);
            }
        }

        if let Some(waker) = self.accept_waker.lock().as_ref() {
            waker.wake_all();
        }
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

/// TCP layer
///
/// Manages TCP port bindings and routes packets to sockets.
pub struct TcpLayer {
    /// Immutable registration snapshots: receiving a packet clones only an
    /// Arc. Registration/removal copy the list only while a reader retains it.
    port_map: IrqRwSpinLock<BTreeMap<u16, Arc<Vec<Weak<TcpSocket>>>>>,
    /// Statistics
    stats: IrqRwSpinLock<NetworkLayerStats>,
    self_weak: Weak<TcpLayer>,
    /// The network this layer belongs to.
    network: crate::network::protocol_stack::LayerNetwork,
}

impl TcpLayer {
    /// Create a new TCP layer
    pub fn new() -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            port_map: IrqRwSpinLock::new(BTreeMap::new()),
            stats: IrqRwSpinLock::new(NetworkLayerStats::default()),
            self_weak: weak.clone(),
            network: crate::network::protocol_stack::LayerNetwork::new(),
        })
    }

    /// Initialize and register the TCP layer with NetworkManager
    ///
    /// Registers with NetworkManager and registers itself with Ipv4Layer
    /// for protocol number 6 (TCP).
    ///
    /// # Panics
    ///
    /// Panics if Ipv4Layer is not registered (must be initialized first).
    pub fn init(network_manager: &Arc<crate::network::NetworkManager>) {
        let layer = Self::new();
        layer.network.attach(network_manager);
        network_manager.register_layer("tcp", layer.clone());

        // Register with IPv4 layer for TCP packets (protocol 6)
        let ipv4 = network_manager
            .get_layer("ip")
            .expect("Ipv4Layer must be initialized before TcpLayer");
        ipv4.register_protocol(crate::network::ipv4::protocol::TCP as u16, layer);
    }

    pub fn create_socket(&self) -> Arc<TcpSocket> {
        TcpSocket::new(self.self_weak.clone())
    }

    /// Register a socket for a specific port
    pub fn register_port(&self, port: u16, socket: Weak<TcpSocket>) {
        // A successful Weak upgrade may become the last strong owner while
        // another CPU closes the socket. Its destructor unregisters from this
        // same map, so keep every upgrade alive until the map guard is gone.
        // Declare these owners before the guard to cover early returns too.
        let mut retained_sockets = Vec::new();
        let candidate = socket.upgrade();
        let mut map = self.port_map.write();
        let entry = map.entry(port).or_default();
        if entry.iter().any(|existing| existing.ptr_eq(&socket)) {
            return;
        }
        if entry.iter().any(|existing| {
            existing
                .upgrade()
                .map(|sock| {
                    let listening = sock.get_state() == TcpState::Listen;
                    retained_sockets.push(sock);
                    listening
                })
                .unwrap_or(false)
                && candidate
                    .as_ref()
                    .map(|sock| sock.get_state() == TcpState::Listen)
                    .unwrap_or(false)
        }) {
            return;
        }
        Arc::make_mut(entry).push(socket);
    }

    /// Unregister a specific socket from a port
    ///
    /// Only removes the given socket from the port's socket list.
    /// The port entry itself is removed only when no sockets remain.
    pub fn unregister_socket(&self, port: u16, socket: &Weak<TcpSocket>) {
        let mut map = self.port_map.write();
        if let Some(sockets) = map.get_mut(&port) {
            Arc::make_mut(sockets).retain(|existing| !existing.ptr_eq(socket));
            if sockets.is_empty() {
                map.remove(&port);
            }
        }
    }

    fn registered_sockets(&self, port: u16) -> Option<Arc<Vec<Weak<TcpSocket>>>> {
        self.port_map.read().get(&port).cloned()
    }

    /// Find socket for a destination port
    pub fn find_socket(
        &self,
        port: u16,
        src_ip: Ipv4Address,
        src_port: u16,
    ) -> Option<Arc<TcpSocket>> {
        // Snapshot only weak registrations under the map lock. An upgraded
        // nonmatching socket can become the final owner and re-enter the map
        // from Drop; neither inspection nor dropping may retain this guard.
        let sockets = self.registered_sockets(port)?;
        let mut listening = None;
        for weak in sockets.iter() {
            if let Some(socket) = weak.upgrade() {
                if socket.matches_peer(src_ip, src_port) {
                    return Some(socket);
                }
                if socket.get_state() == TcpState::Listen {
                    listening = Some(socket);
                }
            }
        }
        listening
    }

    pub fn find_listening_socket(&self, port: u16) -> Option<Arc<TcpSocket>> {
        let sockets = self.registered_sockets(port)?;
        for weak in sockets.iter() {
            if let Some(socket) = weak.upgrade() {
                if socket.get_state() == TcpState::Listen {
                    return Some(socket);
                }
            }
        }
        None
    }

    /// Process an incoming TCP segment.
    ///
    /// # Arguments
    ///
    /// * `src_ip` - IPv4 source address of the segment.
    /// * `dst_ip` - Local IPv4 destination address of the segment.
    /// * `header` - Parsed fixed TCP header.
    /// * `data` - TCP application payload after any options.
    /// * `advertised_mss` - MSS option carried by a SYN, when present.
    pub fn receive_segment(
        &self,
        src_ip: Ipv4Address,
        dst_ip: Ipv4Address,
        header: TcpHeader,
        data: &[u8],
        advertised_mss: Option<u16>,
        advertised_scale: Option<u8>,
    ) {
        {
            let mut stats = self.stats.write();
            stats.packets_received += 1;
            stats.bytes_received += (header.data_offset() + data.len()) as u64;
        }

        let src_port = unsafe { core::ptr::addr_of!(header.src_port).read_unaligned() };
        let dst_port = unsafe { core::ptr::addr_of!(header.dst_port).read_unaligned() };

        if let Some(socket) = self.find_socket(dst_port, src_ip, src_port) {
            socket.process_segment(
                src_ip,
                dst_ip,
                header,
                data,
                advertised_mss,
                advertised_scale,
            );
        } else if should_log_tcp_https(src_port, dst_port) {
            let seq = header.seq_number;
            let ack = header.ack_number;
            let flags = header.flags();
            crate::println!(
                "[tcp] no socket {}.{}.{}.{}:{} -> local:{} flags=0x{:02x} seq={} ack={} len={}",
                src_ip.0[0],
                src_ip.0[1],
                src_ip.0[2],
                src_ip.0[3],
                src_port,
                dst_port,
                flags,
                seq,
                ack,
                data.len()
            );
        }
    }
}

impl NetworkLayer for TcpLayer {
    fn register_protocol(&self, _proto_num: u16, _handler: Arc<dyn NetworkLayer>) {
        // TCP is typically a leaf protocol
    }

    fn send(
        &self,
        _packet: &[u8],
        _context: &LayerContext,
        _next_layers: &[Arc<dyn NetworkLayer>],
    ) -> Result<(), SocketError> {
        // TCP send is handled through sockets
        Ok(())
    }

    fn receive(&self, packet: &[u8], context: Option<&LayerContext>) -> Result<(), SocketError> {
        let mut src_ip = Ipv4Address::new(0, 0, 0, 0);
        let mut dst_ip = Ipv4Address::new(0, 0, 0, 0);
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
        }
        self.receive_packet(src_ip, dst_ip, packet)
    }

    fn name(&self) -> &'static str {
        "TCP"
    }

    fn stats(&self) -> NetworkLayerStats {
        self.stats.read().clone()
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

impl TcpLayer {
    /// Receive a TCP segment with IPv4 addressing information
    pub fn receive_packet(
        &self,
        src_ip: Ipv4Address,
        dst_ip: Ipv4Address,
        packet: &[u8],
    ) -> Result<(), SocketError> {
        let _profile = net_profile::begin(net_profile::Stage::TcpReceive, packet.len(), 0);
        if packet.len() < 20 {
            return Err(SocketError::InvalidPacket);
        }

        let header = TcpHeader::from_bytes(&packet[..20]).ok_or(SocketError::InvalidPacket)?;

        let data_offset = header.data_offset();
        if data_offset < 20 || data_offset > packet.len() {
            return Err(SocketError::InvalidPacket);
        }

        let advertised_mss = if header.flags() & tcp_flags::SYN != 0 {
            parse_tcp_mss_option(&packet[TCP_HEADER_SIZE..data_offset])
        } else {
            None
        };
        let data = &packet[data_offset..];

        let advertised_scale = if header.flags() & tcp_flags::SYN != 0 {
            parse_tcp_window_scale_option(&packet[TCP_HEADER_SIZE..data_offset])
        } else {
            None
        };
        self.receive_segment(
            src_ip,
            dst_ip,
            header,
            data,
            advertised_mss,
            advertised_scale,
        );

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::capability::selectable::Selectable;

    #[test_case]
    fn readiness_subscription_initializes_read_and_write_wakers() {
        let socket = TcpSocket::new(Weak::new());
        let waiter = Arc::new(crate::sync::Waker::new_interruptible("tcp-readiness"));
        let registrations = socket
            .subscribe_readiness(
                crate::object::capability::selectable::ReadyInterest::rw(),
                &waiter,
            )
            .unwrap();
        assert_eq!(registrations.len(), 3);
        assert!(socket.accept_waker.lock().is_some());
        socket.accept_waker.lock().as_ref().unwrap().wake_one();
        socket.recv_waker.lock().as_ref().unwrap().wake_all();
        assert_eq!(registrations[0].generation(), 1);
        assert_eq!(registrations[1].generation(), 1);
        assert!(socket.recv_waker.lock().is_some());
        assert!(socket.send_waker.lock().is_some());
    }

    #[test_case]
    fn receive_window_accumulates_small_drains_since_the_last_advertisement() {
        let socket = TcpSocket::new(Weak::new());
        socket.recv_ack.store(50_000, Ordering::SeqCst);
        let mut header = TcpHeader::new(8081, 1234);
        header.set_flags(tcp_flags::ACK);
        header.ack_number = 50_000;
        header.window_size = 20_000;
        socket.record_advertised_recv_window(&header);
        for drain in 1..=8 {
            assert_eq!(
                socket.update_recv_window_after_drain(MAX_RECV_BUFFER_SIZE - 20_000 - drain * 1024),
                drain == 8,
            );
        }
        header.window_size = 28_192;
        socket.record_advertised_recv_window(&header);
        assert!(!socket.update_recv_window_after_drain(MAX_RECV_BUFFER_SIZE - 29_216));
        // A stale concurrent ACK must not erase a newer advertised edge.
        header.window_size = 20_000;
        socket.record_advertised_recv_window(&header);
        assert!(!socket.update_recv_window_after_drain(MAX_RECV_BUFFER_SIZE - 29_216));
    }

    #[test_case]
    fn receive_window_reopens_zero_and_sub_mss_windows_across_sequence_wrap() {
        assert!(receive_window_update_needed(Some(100), 100, 1));
        assert!(!receive_window_update_needed(Some(100 + 512), 100, 1024));
        assert!(receive_window_update_needed(
            Some(100 + 512),
            100,
            TCP_LOCAL_MSS as u32
        ));
        let ack = u32::MAX - 1000;
        assert!(receive_window_update_needed(
            Some(ack),
            ack,
            TCP_LOCAL_MSS as u32
        ));
        assert!(receive_window_update_needed(
            Some(ack.wrapping_add(20_000)),
            ack,
            28_192
        ));
        assert!(!receive_window_update_needed(
            Some(ack.wrapping_add(28_192)),
            ack,
            20_000
        ));
    }

    #[test_case]
    fn tcp_registry_readers_share_storage_and_keep_stable_snapshots() {
        let layer = TcpLayer::new();
        let first = TcpSocket::new(Arc::downgrade(&layer));
        let second = TcpSocket::new(Arc::downgrade(&layer));
        first.local_port.store(22, Ordering::SeqCst);
        second.local_port.store(22, Ordering::SeqCst);
        layer.register_port(22, Arc::downgrade(&first));
        let in_flight = layer.registered_sockets(22).unwrap();
        let other_packet = layer.registered_sockets(22).unwrap();
        assert!(Arc::ptr_eq(&in_flight, &other_packet));
        // A new connection must not change a packet's existing snapshot.
        layer.register_port(22, Arc::downgrade(&second));
        let next = layer.registered_sockets(22).unwrap();
        assert_eq!(in_flight.len(), 1);
        assert_eq!(next.len(), 2);
        drop(first);
        let after_close = layer.registered_sockets(22).unwrap();
        assert_eq!(after_close.len(), 1);
        assert!(after_close[0].ptr_eq(&Arc::downgrade(&second)));
        assert!(in_flight[0].upgrade().is_none());
        assert_eq!(next.len(), 2);
    }

    #[test_case]
    fn tcp_registry_snapshot_releases_guard_before_last_owner_drop() {
        let layer = TcpLayer::new();
        let socket = TcpSocket::new(Arc::downgrade(&layer));
        socket.local_port.store(22, Ordering::SeqCst);
        layer.register_port(22, Arc::downgrade(&socket));

        let registrations = layer.registered_sockets(22).unwrap();
        assert_eq!(Arc::strong_count(&socket), 1);
        let temporary_owner = registrations[0].upgrade().unwrap();
        drop(socket);
        // Check before Drop so a regression fails instead of hanging a test.
        let guard = layer.port_map.try_write();
        if guard.is_none() {
            core::mem::forget(temporary_owner);
            panic!("TCP registry snapshot retained its map guard");
        }
        drop(guard);
        drop(temporary_owner);
        assert!(layer.registered_sockets(22).is_none());
    }

    #[test_case]
    fn tcp_registry_keeps_duplicate_and_listener_exclusion() {
        let layer = TcpLayer::new();
        let first = TcpSocket::new(Arc::downgrade(&layer));
        let second = TcpSocket::new(Arc::downgrade(&layer));
        first.local_port.store(22, Ordering::SeqCst);
        second.local_port.store(22, Ordering::SeqCst);
        first.set_state(TcpState::Listen);
        second.set_state(TcpState::Listen);

        layer.register_port(22, Arc::downgrade(&first));
        layer.register_port(22, Arc::downgrade(&first));
        layer.register_port(22, Arc::downgrade(&second));
        assert_eq!(layer.registered_sockets(22).unwrap().len(), 1);
        assert!(Arc::ptr_eq(
            &layer.find_listening_socket(22).unwrap(),
            &first
        ));
    }

    #[test_case]
    fn test_tcp_header_creation() {
        let header = TcpHeader::new(8080, 80);

        let src_port = unsafe { core::ptr::addr_of!(header.src_port).read_unaligned() };
        let dst_port = unsafe { core::ptr::addr_of!(header.dst_port).read_unaligned() };
        assert_eq!(src_port, 8080);
        assert_eq!(dst_port, 80);
        assert_eq!(header.flags(), 0);
        assert_eq!(header.data_offset(), 20);
    }

    #[test_case]
    fn test_tcp_flags_constants() {
        assert_eq!(tcp_flags::FIN, 0x01);
        assert_eq!(tcp_flags::SYN, 0x02);
        assert_eq!(tcp_flags::RST, 0x04);
        assert_eq!(tcp_flags::ACK, 0x10);
        assert_eq!(tcp_flags::PSH, 0x08);
    }

    #[test_case]
    fn tcp_payload_segments_fit_the_ethernet_mtu() {
        assert_eq!(TCP_LOCAL_MSS, 1460);
        assert_eq!(
            TCP_LOCAL_MSS + TCP_HEADER_SIZE + IPV4_HEADER_SIZE,
            crate::network::ethernet::ETHERNET_MTU
        );
    }

    #[test_case]
    fn player_api_request_uses_the_negotiated_tcp_mss() {
        let chunk_lengths: Vec<usize> = [0u8; 2117]
            .chunks(effective_tcp_mss(1400))
            .map(<[u8]>::len)
            .collect();
        assert_eq!(chunk_lengths, [1400, 717]);
    }

    #[test_case]
    fn tcp_mss_option_round_trips_with_other_options() {
        let mss = tcp_mss_option(1400);
        assert_eq!(mss, [TCP_OPTION_MSS, TCP_OPTION_MSS_LENGTH, 0x05, 0x78]);
        assert_eq!(parse_tcp_mss_option(&mss), Some(1400));
        assert_eq!(
            parse_tcp_mss_option(&[TCP_OPTION_NOP, TCP_OPTION_NOP, 2, 4, 0x05, 0x78, 0, 0]),
            Some(1400)
        );
    }

    #[test_case]
    fn malformed_or_zero_tcp_mss_options_are_ignored() {
        assert_eq!(parse_tcp_mss_option(&[TCP_OPTION_MSS, 3, 0x05]), None);
        assert_eq!(
            parse_tcp_mss_option(&[TCP_OPTION_MSS, TCP_OPTION_MSS_LENGTH, 0, 0]),
            None
        );
    }

    #[test_case]
    fn tcp_mss_option_is_part_of_the_header_and_checksum() {
        let local_ip = [192, 0, 2, 1];
        let remote_ip = [192, 0, 2, 2];
        let options = tcp_mss_option(1400);
        let mut header = TcpHeader::new(49152, 443);
        header.seq_number = 1000;
        header.set_flags(tcp_flags::SYN);
        header.set_data_offset(TCP_HEADER_SIZE + options.len());
        header.checksum =
            header.calculate_checksum_with_options(local_ip, remote_ip, &options, &[]);

        // SAFETY: `header.checksum` is initialized and `read_unaligned` handles the packed field.
        let checksum = unsafe { core::ptr::addr_of!(header.checksum).read_unaligned() };
        assert_eq!(header.data_offset(), 24);
        assert_ne!(checksum, 0);
        assert_eq!(parse_tcp_mss_option(&options), Some(1400));
    }

    #[test_case]
    fn absent_and_oversized_peer_mss_values_are_bounded() {
        assert_eq!(effective_tcp_mss(TCP_IPV4_DEFAULT_MSS), 536);
        assert_eq!(effective_tcp_mss(1400), 1400);
        assert_eq!(effective_tcp_mss(u16::MAX), TCP_LOCAL_MSS);
    }

    #[test_case]
    fn test_tcp_state_transitions() {
        let tcp_layer = TcpLayer::new();
        let socket = TcpSocket::new(Arc::downgrade(&tcp_layer));

        assert_eq!(socket.get_state(), TcpState::Closed);

        socket.set_state(TcpState::Listen);
        assert_eq!(socket.get_state(), TcpState::Listen);

        socket.set_state(TcpState::SynSent);
        assert_eq!(socket.get_state(), TcpState::SynSent);

        socket.set_state(TcpState::Established);
        assert_eq!(socket.get_state(), TcpState::Established);
    }

    #[test_case]
    fn pending_connect_error_is_ready_and_consumed_once() {
        let tcp_layer = TcpLayer::new();
        let socket = TcpSocket::new(Arc::downgrade(&tcp_layer));
        socket.set_state(TcpState::SynSent);

        socket.handle_rst();

        let ready = crate::object::capability::Selectable::current_ready(
            socket.as_ref(),
            crate::object::capability::selectable::ReadyInterest {
                read: false,
                write: true,
                except: true,
            },
        );
        assert!(ready.write);
        assert!(ready.except);
        assert!(SocketControl::has_pending_error(socket.as_ref()));
        assert_eq!(
            SocketControl::take_pending_error(socket.as_ref()),
            Some(SocketError::ConnectionRefused)
        );
        assert!(!SocketControl::has_pending_error(socket.as_ref()));
        assert_eq!(SocketControl::take_pending_error(socket.as_ref()), None);
    }

    #[test_case]
    fn tcp_bind_zero_allocates_an_ephemeral_port() {
        let tcp_layer = TcpLayer::new();
        let socket = TcpSocket::new(Arc::downgrade(&tcp_layer));

        SocketControl::bind(
            socket.as_ref(),
            &SocketAddress::Inet(Inet4SocketAddress::new([0, 0, 0, 0], 0)),
        )
        .expect("binding port zero should allocate an ephemeral port");

        let SocketAddress::Inet(local) =
            SocketControl::getsockname(socket.as_ref()).expect("bound socket has a local address")
        else {
            panic!("TCP local address must be IPv4");
        };
        assert!(local.port >= 49152);
    }

    #[test_case]
    fn listener_becomes_readable_when_a_connection_can_be_accepted() {
        let tcp_layer = TcpLayer::new();
        let listener = TcpSocket::new(Arc::downgrade(&tcp_layer));
        let client = TcpSocket::new(Arc::downgrade(&tcp_layer));
        let address = SocketAddress::Inet(Inet4SocketAddress::new([127, 0, 0, 1], 24_680));

        SocketControl::bind(listener.as_ref(), &address).expect("listener bind should succeed");
        SocketControl::listen(listener.as_ref(), 16).expect("listener should start listening");
        SocketControl::connect(client.as_ref(), &address).expect("loopback connect should succeed");

        let ready = crate::object::capability::Selectable::current_ready(
            listener.as_ref(),
            crate::object::capability::selectable::ReadyInterest::read(),
        );
        assert!(ready.read);

        SocketControl::accept(listener.as_ref()).expect("pending connection should be accepted");
        let ready_after_accept = crate::object::capability::Selectable::current_ready(
            listener.as_ref(),
            crate::object::capability::selectable::ReadyInterest::read(),
        );
        assert!(!ready_after_accept.read);
    }

    #[test_case]
    fn sendto_uses_the_connected_tcp_peer_without_retargeting() {
        use crate::network::socket::SocketObject;

        let tcp_layer = TcpLayer::new();
        let listener = TcpSocket::new(Arc::downgrade(&tcp_layer));
        let client = TcpSocket::new(Arc::downgrade(&tcp_layer));
        assert_eq!(
            client.sendto(b"request", &SocketAddress::Unspecified, 0),
            Err(SocketError::NotConnected)
        );

        let address = SocketAddress::Inet(Inet4SocketAddress::new([127, 0, 0, 1], 24_681));
        SocketControl::bind(listener.as_ref(), &address).unwrap();
        SocketControl::listen(listener.as_ref(), 1).unwrap();
        SocketControl::connect(client.as_ref(), &address).unwrap();
        let server = SocketControl::accept(listener.as_ref()).unwrap();
        server.as_selectable().unwrap().set_nonblocking(true);

        assert_eq!(
            client.sendto(b"GET", &SocketAddress::Unspecified, 0x4000),
            Ok(3)
        );
        let mut buffer = [0u8; 3];
        assert_eq!(server.read(&mut buffer).unwrap(), 3);
        assert_eq!(&buffer, b"GET");

        let other = SocketAddress::Inet(Inet4SocketAddress::new([192, 0, 2, 1], 80));
        assert_eq!(client.sendto(b" / ", &other, 0), Ok(3));
        assert_eq!(
            SocketControl::getpeername(client.as_ref()).unwrap(),
            address
        );
        assert_eq!(server.read(&mut buffer).unwrap(), 3);
        assert_eq!(&buffer, b" / ");
    }

    #[test_case]
    fn local_write_half_close_keeps_the_receive_side_open() {
        for state in [
            TcpState::Established,
            TcpState::FinWait1,
            TcpState::FinWait2,
        ] {
            assert!(tcp_receive_side_open(state));
        }
        assert!(!tcp_send_side_open(TcpState::FinWait1));
        assert!(!tcp_send_side_open(TcpState::FinWait2));
        assert!(tcp_connection_present(TcpState::FinWait1));
        assert!(tcp_connection_present(TcpState::FinWait2));
    }

    #[test_case]
    fn peer_write_half_close_keeps_the_send_side_open() {
        assert!(tcp_receive_side_eof(TcpState::CloseWait));
        assert!(tcp_send_side_open(TcpState::CloseWait));
        assert!(tcp_connection_present(TcpState::CloseWait));
    }

    #[test_case]
    fn peer_fin_advances_active_close_states() {
        assert_eq!(
            state_after_peer_fin(TcpState::Established, false),
            TcpState::CloseWait
        );
        assert_eq!(
            state_after_peer_fin(TcpState::FinWait1, false),
            TcpState::Closing
        );
        assert_eq!(
            state_after_peer_fin(TcpState::FinWait1, true),
            TcpState::TimeWait
        );
        assert_eq!(
            state_after_peer_fin(TcpState::FinWait2, true),
            TcpState::TimeWait
        );
    }

    #[test_case]
    fn fin_wait_receive_without_data_would_block_instead_of_disconnect() {
        let tcp_layer = TcpLayer::new();
        let socket = TcpSocket::new(Arc::downgrade(&tcp_layer));
        let mut buffer = [0u8; 1];

        socket.set_state(TcpState::FinWait1);
        assert_eq!(socket.recv_data(&mut buffer), Err(SocketError::WouldBlock));
        socket.set_state(TcpState::FinWait2);
        assert_eq!(socket.recv_data(&mut buffer), Err(SocketError::WouldBlock));
    }

    #[test_case]
    fn acknowledging_local_fin_advances_to_fin_wait_2() {
        let tcp_layer = TcpLayer::new();
        let socket = TcpSocket::new(Arc::downgrade(&tcp_layer));

        socket.set_state(TcpState::FinWait1);
        socket.send_seq.store(1001, Ordering::SeqCst);
        socket.handle_close_ack(1001);

        assert_eq!(socket.get_state(), TcpState::FinWait2);
    }

    #[test_case]
    fn test_tcp_checksum() {
        let local_ip = [192, 168, 1, 100];
        let dest_ip = [192, 168, 1, 1];
        let data = b"test";

        let mut header = TcpHeader::new(1234, 5678);
        header.seq_number = 1000;
        header.ack_number = 2000;

        let checksum = header.calculate_checksum(local_ip, dest_ip, data);

        assert_ne!(checksum, 0);
    }

    #[test_case]
    fn retransmission_timer_retargets_only_when_the_unacked_head_changes() {
        assert!(retransmission_head_changed(None, Some(10)));
        assert!(!retransmission_head_changed(Some(10), Some(10)));
        assert!(retransmission_head_changed(Some(10), Some(20)));
        assert!(retransmission_head_changed(Some(20), None));
    }

    #[test_case]
    fn retransmission_deadline_uses_the_head_transmit_time_and_saturates() {
        assert_eq!(retransmission_deadline_ns(100, 2), 102);
        assert_eq!(retransmission_deadline_ns(u64::MAX - 1, 1), u64::MAX);
    }

    #[test_case]
    fn rto_nanosecond_bounds_preserve_the_legacy_durations() {
        assert_eq!(TcpSocket::INITIAL_RTO_NS, crate::timer::ms_to_ns(1_000));
        assert_eq!(TcpSocket::MIN_RTO_NS, crate::timer::ms_to_ns(10));
        assert_eq!(TcpSocket::MAX_RTO_NS, crate::timer::ms_to_ns(120_000));
    }

    #[test_case]
    fn retransmission_timeout_backoff_doubles_once_per_timeout() {
        let mut rto_ns = TcpSocket::INITIAL_RTO_NS;
        for expected_ms in [
            2_000, 4_000, 8_000, 16_000, 32_000, 64_000, 120_000, 120_000,
        ] {
            rto_ns = backed_off_retransmission_timeout_ns(rto_ns);
            assert_eq!(rto_ns, crate::timer::ms_to_ns(expected_ms));
        }
    }

    #[test_case]
    fn stale_retransmission_requests_do_not_match_a_new_head() {
        assert!(retransmission_request_matches_head(10, Some(10)));
        assert!(!retransmission_request_matches_head(10, Some(20)));
        assert!(!retransmission_request_matches_head(10, None));
    }
}
