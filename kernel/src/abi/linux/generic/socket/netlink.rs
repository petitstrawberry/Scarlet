//! Linux NETLINK_ROUTE adapter for native network state observations.
//!
//! The socket answers rtnetlink queries from the native state of the network
//! domain it was made in: `RTM_GETLINK`, `RTM_GETADDR` (IPv4) and
//! `RTM_GETROUTE` (IPv4), as dumps or for one link. Requests that would
//! change the state are refused with `EOPNOTSUPP`; native tools configure
//! the network. Nothing is multicast to the socket.
use super::*;
use crate::fs::{FileMetadata, FilePermission, FileType, SeekFrom};
use crate::network::NetworkManager;
use crate::object::capability::{
    ControlOps, FileObject, MemoryMappingOps, ReadyInterest, ReadySet, SelectWaitOutcome, StreamOps,
};
use crate::sync::IrqSpinLock;
use crate::sync::waker::{WaitResult, Waker};
use alloc::collections::VecDeque;
use core::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering},
};

const AF_NETLINK: u16 = 16;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_MULTI: u16 = 2;
const NLM_F_ACK: u16 = 4;
const NLM_F_DUMP: u16 = 0x300;

const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
const RTM_GETADDR: u16 = 22;
const RTM_NEWROUTE: u16 = 24;
const RTM_GETROUTE: u16 = 26;

const IFLA_ADDRESS: u16 = 1;
const IFLA_BROADCAST: u16 = 2;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;
const IFLA_TXQLEN: u16 = 13;
const IFLA_OPERSTATE: u16 = 16;

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_LABEL: u16 = 3;
const IFA_BROADCAST: u16 = 4;

const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PRIORITY: u16 = 6;
const RTA_PREFSRC: u16 = 7;
const RTA_TABLE: u16 = 15;

const IFF_UP: u32 = 0x1;
const IFF_BROADCAST: u32 = 0x2;
const IFF_LOOPBACK: u32 = 0x8;
const IFF_RUNNING: u32 = 0x40;
const IFF_MULTICAST: u32 = 0x1000;
const IFF_LOWER_UP: u32 = 0x10000;

const AF_UNSPEC_U8: u8 = 0;
const AF_INET_U8: u8 = 2;
const ARPHRD_ETHER: u16 = 1;
const ARPHRD_LOOPBACK: u16 = 772;
const RT_TABLE_MAIN: u8 = 254;
const RT_SCOPE_UNIVERSE: u8 = 0;
const RT_SCOPE_LINK: u8 = 253;
const RT_SCOPE_HOST: u8 = 254;
const RTPROT_KERNEL: u8 = 2;
const RTPROT_BOOT: u8 = 3;
const RTN_UNICAST: u8 = 1;
const IFA_F_PERMANENT: u8 = 0x80;

/// Most bytes of whole messages one datagram carries.
const DATAGRAM_LIMIT: usize = 8192;

const SO_RCVBUF_COMPAT: i32 = 8;
const SO_RCVBUFFORCE_COMPAT: i32 = 33;
const SO_TIMESTAMP_COMPAT: i32 = 29;

pub struct RouteSocket {
    kind: i32,
    protocol: i32,
    bound: AtomicBool,
    passcred: AtomicBool,
    nonblocking: AtomicBool,
    receive_buffer: AtomicI32,
    /// The domain whose state the socket reports.
    network: Option<Arc<NetworkManager>>,
    /// The socket's port ID: its bound one, or the process ID.
    port: AtomicU32,
    /// Answers waiting to be read, one datagram each.
    queue: IrqSpinLock<VecDeque<Vec<u8>>>,
    readable: Waker,
}

pub fn from_object(object: &KernelObject) -> Option<&RouteSocket> {
    object.as_file()?.as_any().downcast_ref()
}

pub fn create(
    abi: &mut LinuxAbi,
    task: &crate::task::Task,
    kind: i32,
    flags: i32,
    protocol: i32,
) -> usize {
    if !matches!(kind, SOCK_DGRAM | SOCK_RAW) || flags & !(SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 {
        return errno::to_result(errno::EINVAL);
    }
    let socket = Arc::new(RouteSocket {
        kind,
        protocol,
        bound: AtomicBool::new(false),
        passcred: AtomicBool::new(false),
        nonblocking: AtomicBool::new(flags & SOCK_NONBLOCK != 0),
        receive_buffer: AtomicI32::new(212_992),
        network: NetworkManager::current(),
        port: AtomicU32::new(0),
        queue: IrqSpinLock::new(VecDeque::new()),
        readable: Waker::new_interruptible("netlink_route"),
    });
    let handle = match task.handle_table.insert(KernelObject::File(socket)) {
        Ok(handle) => handle,
        Err(_) => return errno::to_result(errno::EMFILE),
    };
    match abi.allocate_fd(handle) {
        Ok(fd) => {
            let _ = abi.set_fd_flags(
                fd,
                if flags & SOCK_CLOEXEC != 0 {
                    FD_CLOEXEC
                } else {
                    0
                },
            );
            let _ = abi.set_file_status_flags(
                fd,
                if flags & SOCK_NONBLOCK != 0 {
                    O_NONBLOCK as u32
                } else {
                    0
                },
            );
            fd
        }
        Err(_) => {
            let _ = task.handle_table.remove(handle);
            errno::to_result(errno::EMFILE)
        }
    }
}

impl RouteSocket {
    pub fn send_message(
        &self,
        task: &crate::task::Task,
        address: usize,
        length: usize,
        destination: usize,
        destination_length: usize,
    ) -> usize {
        if length > 65536 {
            return errno::to_result(errno::EMSGSIZE);
        }
        if destination != 0 && destination_length > 0 {
            if destination_length < 2 || destination_length > 128 {
                return errno::to_result(errno::EINVAL);
            }
            let mut bytes = [0u8; 128];
            if copy_from_user(task, destination, &mut bytes[..destination_length]).is_err() {
                return errno::to_result(errno::EFAULT);
            }
            if u16::from_ne_bytes(bytes[..2].try_into().unwrap()) != 16 {
                return errno::to_result(errno::EAFNOSUPPORT);
            }
        }
        let mut data = Vec::new();
        if data.try_reserve_exact(length).is_err() {
            return errno::to_result(errno::ENOMEM);
        }
        data.resize(length, 0);
        if copy_from_user(task, address, &mut data).is_err() {
            return errno::to_result(errno::EFAULT);
        }
        self.handle_requests(task, &data);
        length
    }

    /// sendmsg: the iovecs' bytes, as one request datagram.
    pub fn send_msghdr(&self, task: &crate::task::Task, address: usize) -> usize {
        (|| -> Result<usize, usize> {
            let msg = read_linux_msghdr(task, address)?;
            if msg.msg_iovlen > 1024 {
                return Err(errno::EINVAL);
            }
            let iovecs = read_linux_iovecs(task, msg.msg_iov as usize, msg.msg_iovlen as usize)?;
            let mut data = Vec::new();
            for iov in iovecs {
                let length = iov.iov_len as usize;
                if data.len() + length > 65536 {
                    return Err(errno::EMSGSIZE);
                }
                let start = data.len();
                data.try_reserve(length).map_err(|_| errno::ENOMEM)?;
                data.resize(start + length, 0);
                copy_from_user(task, iov.iov_base as usize, &mut data[start..])
                    .map_err(|_| errno::EFAULT)?;
            }
            self.handle_requests(task, &data);
            Ok(data.len())
        })()
        .unwrap_or_else(errno::to_result)
    }

    /// The socket's port ID, the process ID unless bound to another.
    fn port_id(&self, task: &crate::task::Task) -> u32 {
        let port = self.port.load(Ordering::Acquire);
        if port != 0 {
            return port;
        }
        let pid = task
            .get_namespace()
            .resolve_local_id(task.get_thread_group_id())
            .unwrap_or(0) as u32;
        match self
            .port
            .compare_exchange(0, pid, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => pid,
            Err(current) => current,
        }
    }

    /// The socket's address, as getsockname reports it.
    pub fn local_address(&self, task: &crate::task::Task) -> [u8; 12] {
        let mut address = [0u8; 12];
        address[..2].copy_from_slice(&AF_NETLINK.to_ne_bytes());
        address[4..8].copy_from_slice(&self.port_id(task).to_ne_bytes());
        address
    }

    fn handle_requests(&self, task: &crate::task::Task, data: &[u8]) {
        let port = self.port_id(task);
        let mut offset = 0;
        let mut answers = Vec::new();
        while offset + 16 <= data.len() {
            let length = u32::from_ne_bytes(data[offset..offset + 4].try_into().unwrap()) as usize;
            if length < 16 || offset + length > data.len() {
                break;
            }
            let request = &data[offset..offset + length];
            answers.extend(answer(self.network.as_deref(), request, port));
            offset += align(length);
        }
        if answers.is_empty() {
            return;
        }
        let mut queue = self.queue.lock();
        queue.extend(answers);
        drop(queue);
        self.readable.wake_all();
    }

    /// The next answer datagram, removed unless `peek`.
    fn next_datagram(
        &self,
        task: &crate::task::Task,
        flags: i32,
        peek: bool,
    ) -> Result<Vec<u8>, usize> {
        loop {
            {
                let mut queue = self.queue.lock();
                if let Some(front) = queue.front() {
                    return Ok(if peek {
                        front.clone()
                    } else {
                        queue.pop_front().unwrap()
                    });
                }
            }
            if self.nonblocking.load(Ordering::Acquire) || flags & MSG_DONTWAIT != 0 {
                return Err(errno::EAGAIN);
            }
            if self
                .readable
                .wait_result(task.get_id(), task.get_trapframe())
                == WaitResult::Interrupted
                && self.queue.lock().is_empty()
            {
                return Err(errno::EINTR);
            }
        }
    }

    /// recvfrom: one datagram into `address`, the kernel as its sender.
    pub fn receive_buffer(
        &self,
        task: &crate::task::Task,
        address: usize,
        length: usize,
        flags: i32,
        source: usize,
        source_length: usize,
    ) -> usize {
        (|| -> Result<usize, usize> {
            let datagram = self.next_datagram(task, flags, flags & MSG_PEEK as i32 != 0)?;
            let copied = datagram.len().min(length);
            copy_to_user(task, address, &datagram[..copied]).map_err(|_| errno::EFAULT)?;
            if source != 0 && source_length != 0 {
                let mut size = [0u8; 4];
                copy_from_user(task, source_length, &mut size).map_err(|_| errno::EFAULT)?;
                let mut sender = [0u8; 12];
                sender[..2].copy_from_slice(&AF_NETLINK.to_ne_bytes());
                let count = (u32::from_ne_bytes(size) as usize).min(12);
                copy_to_user(task, source, &sender[..count]).map_err(|_| errno::EFAULT)?;
                copy_to_user(task, source_length, &12u32.to_ne_bytes())
                    .map_err(|_| errno::EFAULT)?;
            }
            Ok(if flags & MSG_TRUNC as i32 != 0 {
                datagram.len()
            } else {
                copied
            })
        })()
        .unwrap_or_else(errno::to_result)
    }

    pub fn bind(&self, task: &crate::task::Task, address: usize, length: usize) -> usize {
        if length != 12 {
            return errno::to_result(errno::EINVAL);
        }
        let mut bytes = [0u8; 12];
        if copy_from_user(task, address, &mut bytes).is_err() {
            return errno::to_result(errno::EFAULT);
        }
        let pid = u32::from_ne_bytes(bytes[4..8].try_into().unwrap());
        if u16::from_ne_bytes(bytes[..2].try_into().unwrap()) != 16
            || (pid != 0
                && task
                    .get_namespace()
                    .resolve_local_id(task.get_thread_group_id())
                    != Some(pid as usize))
        {
            return errno::to_result(errno::EINVAL);
        }
        if self.bound.swap(true, Ordering::AcqRel) {
            return errno::to_result(errno::EINVAL);
        }
        if pid != 0 {
            self.port.store(pid, Ordering::Release);
        }
        0
    }

    pub fn set_option(
        &self,
        task: &crate::task::Task,
        level: i32,
        name: i32,
        address: usize,
        length: usize,
    ) -> usize {
        if level != SOL_SOCKET
            || !matches!(
                name,
                SO_PASSCRED | SO_RCVBUF_COMPAT | SO_RCVBUFFORCE_COMPAT | SO_TIMESTAMP_COMPAT
            )
        {
            return errno::to_result(errno::ENOPROTOOPT);
        }
        if length != 4 {
            return errno::to_result(errno::EINVAL);
        }
        let mut bytes = [0; 4];
        if copy_from_user(task, address, &mut bytes).is_err() {
            return errno::to_result(errno::EFAULT);
        }
        let value = i32::from_ne_bytes(bytes);
        if name == SO_PASSCRED || name == SO_TIMESTAMP_COMPAT {
            self.passcred.store(value != 0, Ordering::Release);
        } else {
            if value < 0 {
                return errno::to_result(errno::EINVAL);
            }
            self.receive_buffer
                .store(value.max(4096), Ordering::Release);
        }
        0
    }

    pub fn get_option(
        &self,
        task: &crate::task::Task,
        level: i32,
        name: i32,
        address: usize,
        length_ptr: usize,
    ) -> usize {
        if level != SOL_SOCKET {
            return errno::to_result(errno::ENOPROTOOPT);
        }
        let value = match name {
            SO_RCVBUF_COMPAT => self.receive_buffer.load(Ordering::Acquire),
            SO_PASSCRED => i32::from(self.passcred.load(Ordering::Acquire)),
            SO_TYPE => self.kind,
            SO_ERROR => 0,
            _ => return errno::to_result(errno::ENOPROTOOPT),
        };
        let mut length_bytes = [0; 4];
        if copy_from_user(task, length_ptr, &mut length_bytes).is_err() {
            return errno::to_result(errno::EFAULT);
        }
        let count = (u32::from_ne_bytes(length_bytes) as usize).min(4);
        if copy_to_user(task, address, &value.to_ne_bytes()[..count]).is_err()
            || copy_to_user(task, length_ptr, &(count as u32).to_ne_bytes()).is_err()
        {
            return errno::to_result(errno::EFAULT);
        }
        0
    }

    /// recvmsg: one datagram over the iovecs, the kernel as its sender.
    pub fn receive_message(&self, task: &crate::task::Task, address: usize, flags: i32) -> usize {
        (|| -> Result<usize, usize> {
            let mut msg = read_linux_msghdr(task, address)?;
            if msg.msg_iovlen > 1024 {
                return Err(errno::EINVAL);
            }
            let iovecs = read_linux_iovecs(task, msg.msg_iov as usize, msg.msg_iovlen as usize)?;
            let datagram = self.next_datagram(task, flags, flags & MSG_PEEK as i32 != 0)?;
            let mut copied = 0;
            for iov in iovecs {
                let count = (iov.iov_len as usize).min(datagram.len() - copied);
                if count > 0 {
                    copy_to_user(
                        task,
                        iov.iov_base as usize,
                        &datagram[copied..copied + count],
                    )
                    .map_err(|_| errno::EFAULT)?;
                    copied += count;
                }
                if copied == datagram.len() {
                    break;
                }
            }
            msg.msg_flags = if copied < datagram.len() {
                MSG_TRUNC
            } else {
                0
            };
            if msg.msg_name != 0 {
                let mut sender = [0u8; 12];
                sender[..2].copy_from_slice(&AF_NETLINK.to_ne_bytes());
                let count = (msg.msg_namelen as usize).min(12);
                copy_to_user(task, msg.msg_name as usize, &sender[..count])
                    .map_err(|_| errno::EFAULT)?;
                msg.msg_namelen = 12;
            }
            msg.msg_controllen = 0;
            let bytes = unsafe {
                core::slice::from_raw_parts(
                    (&msg as *const LinuxMsghdr).cast::<u8>(),
                    size_of::<LinuxMsghdr>(),
                )
            };
            copy_to_user(task, address, bytes).map_err(|_| errno::EFAULT)?;
            Ok(if flags & MSG_TRUNC as i32 != 0 {
                datagram.len()
            } else {
                copied
            })
        })()
        .unwrap_or_else(errno::to_result)
    }
}

fn align(length: usize) -> usize {
    (length + 3) & !3
}

/// An rtattr of `kind` holding `data`, padded to four bytes.
fn attribute(message: &mut Vec<u8>, kind: u16, data: &[u8]) {
    message.extend_from_slice(&((4 + data.len()) as u16).to_ne_bytes());
    message.extend_from_slice(&kind.to_ne_bytes());
    message.extend_from_slice(data);
    message.resize(align(message.len()), 0);
}

/// A netlink message of `kind` with `body` (its fixed header and attributes).
fn message(kind: u16, flags: u16, sequence: u32, port: u32, body: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(16 + body.len());
    message.extend_from_slice(&((16 + body.len()) as u32).to_ne_bytes());
    message.extend_from_slice(&kind.to_ne_bytes());
    message.extend_from_slice(&flags.to_ne_bytes());
    message.extend_from_slice(&sequence.to_ne_bytes());
    message.extend_from_slice(&port.to_ne_bytes());
    message.extend_from_slice(body);
    message.resize(align(message.len()), 0);
    message
}

/// An NLMSG_ERROR answering `request` with `error` (0 acknowledges it).
fn error_message(request: &[u8], error: i32, port: u32) -> Vec<u8> {
    let sequence = u32::from_ne_bytes(request[8..12].try_into().unwrap());
    let mut body = Vec::with_capacity(20);
    body.extend_from_slice(&error.to_ne_bytes());
    body.extend_from_slice(&request[..16]);
    message(NLMSG_ERROR, 0, sequence, port, &body)
}

/// Whole messages packed into datagrams of at most DATAGRAM_LIMIT bytes.
fn datagrams(messages: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut datagrams: Vec<Vec<u8>> = Vec::new();
    for message in messages {
        match datagrams.last_mut() {
            Some(last) if last.len() + message.len() <= DATAGRAM_LIMIT => {
                last.extend_from_slice(&message)
            }
            _ => datagrams.push(message),
        }
    }
    datagrams
}

struct Link {
    index: u32,
    name: String,
    mac: [u8; 6],
    up: bool,
    mtu: u32,
    loopback: bool,
}

fn links(network: &NetworkManager) -> Vec<Link> {
    network
        .link_snapshot()
        .into_iter()
        .filter_map(|link| {
            let name = String::from(link.interface_name()?);
            Some(Link {
                index: link.id as u32,
                loopback: name == "lo",
                name,
                mac: link.mac_address,
                up: link.is_up(),
                mtu: link.mtu,
            })
        })
        .collect()
}

fn ipv4(network: &NetworkManager) -> Option<Arc<dyn crate::network::NetworkLayer>> {
    network.get_layer("ip")
}

fn link_message(link: &Link, flags: u16, sequence: u32, port: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(AF_UNSPEC_U8);
    body.push(0);
    body.extend_from_slice(
        &(if link.loopback {
            ARPHRD_LOOPBACK
        } else {
            ARPHRD_ETHER
        })
        .to_ne_bytes(),
    );
    body.extend_from_slice(&(link.index as i32).to_ne_bytes());
    body.extend_from_slice(&link_flags(link).to_ne_bytes());
    body.extend_from_slice(&u32::MAX.to_ne_bytes());
    let mut name = Vec::from(link.name.as_bytes());
    name.push(0);
    attribute(&mut body, IFLA_IFNAME, &name);
    attribute(&mut body, IFLA_ADDRESS, &link.mac);
    attribute(
        &mut body,
        IFLA_BROADCAST,
        if link.loopback { &[0; 6] } else { &[0xff; 6] },
    );
    attribute(&mut body, IFLA_MTU, &link.mtu.to_ne_bytes());
    attribute(&mut body, IFLA_TXQLEN, &1000u32.to_ne_bytes());
    // IF_OPER_UP or IF_OPER_DOWN.
    attribute(&mut body, IFLA_OPERSTATE, &[if link.up { 6 } else { 2 }]);
    message(RTM_NEWLINK, flags, sequence, port, &body)
}

fn prefix_length(mask: crate::network::ipv4::Ipv4Address) -> u8 {
    u32::from_be_bytes(mask.0).count_ones() as u8
}

fn address_messages(network: &NetworkManager, sequence: u32, port: u32) -> Vec<Vec<u8>> {
    let Some(layer) = ipv4(network) else {
        return Vec::new();
    };
    let Some(ip) = layer
        .as_any()
        .downcast_ref::<crate::network::ipv4::Ipv4Layer>()
    else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    for link in links(network) {
        for info in ip.get_addresses(&link.name) {
            let mut body = Vec::new();
            body.push(AF_INET_U8);
            body.push(prefix_length(info.netmask));
            body.push(IFA_F_PERMANENT);
            body.push(if info.address.0[0] == 127 {
                RT_SCOPE_HOST
            } else {
                RT_SCOPE_UNIVERSE
            });
            body.extend_from_slice(&link.index.to_ne_bytes());
            attribute(&mut body, IFA_ADDRESS, &info.address.0);
            attribute(&mut body, IFA_LOCAL, &info.address.0);
            if let Some(broadcast) = info.broadcast {
                attribute(&mut body, IFA_BROADCAST, &broadcast.0);
            }
            let mut name = Vec::from(link.name.as_bytes());
            name.push(0);
            attribute(&mut body, IFA_LABEL, &name);
            messages.push(message(RTM_NEWADDR, NLM_F_MULTI, sequence, port, &body));
        }
    }
    messages
}

fn route_messages(network: &NetworkManager, sequence: u32, port: u32) -> Vec<Vec<u8>> {
    let Some(layer) = ipv4(network) else {
        return Vec::new();
    };
    let Some(ip) = layer
        .as_any()
        .downcast_ref::<crate::network::ipv4::Ipv4Layer>()
    else {
        return Vec::new();
    };
    let links = links(network);
    let mut messages = Vec::new();
    for route in ip.routes() {
        let Some(link) = links.iter().find(|link| link.name == route.interface) else {
            continue;
        };
        let destination_length = prefix_length(route.netmask);
        let mut body = Vec::new();
        body.push(AF_INET_U8);
        body.push(destination_length);
        body.push(0); // source length
        body.push(0); // TOS
        body.push(RT_TABLE_MAIN);
        body.push(if route.gateway.is_some() {
            RTPROT_BOOT
        } else {
            RTPROT_KERNEL
        });
        body.push(if route.gateway.is_some() {
            RT_SCOPE_UNIVERSE
        } else {
            RT_SCOPE_LINK
        });
        body.push(RTN_UNICAST);
        body.extend_from_slice(&0u32.to_ne_bytes());
        attribute(
            &mut body,
            RTA_TABLE,
            &u32::from(RT_TABLE_MAIN).to_ne_bytes(),
        );
        if destination_length > 0 {
            attribute(&mut body, RTA_DST, &route.destination.0);
        }
        if let Some(gateway) = route.gateway {
            attribute(&mut body, RTA_GATEWAY, &gateway.0);
        } else if let Some(source) = ip.get_primary_ip(&route.interface) {
            attribute(&mut body, RTA_PREFSRC, &source.0);
        }
        attribute(&mut body, RTA_OIF, &link.index.to_ne_bytes());
        if route.metric != 0 {
            attribute(&mut body, RTA_PRIORITY, &route.metric.to_ne_bytes());
        }
        messages.push(message(RTM_NEWROUTE, NLM_F_MULTI, sequence, port, &body));
    }
    messages
}

/// The datagrams answering one request message.
fn answer(network: Option<&NetworkManager>, request: &[u8], port: u32) -> Vec<Vec<u8>> {
    let kind = u16::from_ne_bytes(request[4..6].try_into().unwrap());
    let flags = u16::from_ne_bytes(request[6..8].try_into().unwrap());
    let sequence = u32::from_ne_bytes(request[8..12].try_into().unwrap());
    let payload = &request[16..];
    // Control messages carry nothing to answer.
    if kind < 16 {
        return Vec::new();
    }
    let family = payload.first().copied().unwrap_or(AF_UNSPEC_U8);
    let dump = flags & NLM_F_DUMP == NLM_F_DUMP;
    let mut messages = Vec::new();
    match (kind, network) {
        (RTM_GETLINK, Some(network)) if dump => {
            messages.extend(
                links(network)
                    .iter()
                    .map(|link| link_message(link, NLM_F_MULTI, sequence, port)),
            );
        }
        (RTM_GETLINK, Some(network)) => {
            // ifinfomsg: family, pad, type, index.
            let index = payload
                .get(4..8)
                .map(|bytes| i32::from_ne_bytes(bytes.try_into().unwrap()))
                .unwrap_or(0);
            return match links(network)
                .iter()
                .find(|link| link.index as i32 == index)
            {
                Some(link) => {
                    let mut answers = alloc::vec![link_message(link, 0, sequence, port)];
                    if flags & NLM_F_ACK != 0 {
                        answers.push(error_message(request, 0, port));
                    }
                    answers
                }
                None => alloc::vec![error_message(request, -(errno::ENODEV as i32), port)],
            };
        }
        (RTM_GETADDR, Some(network)) if dump => {
            if matches!(family, AF_UNSPEC_U8 | AF_INET_U8) {
                messages.extend(address_messages(network, sequence, port));
            }
        }
        (RTM_GETROUTE, Some(network)) if dump => {
            if matches!(family, AF_UNSPEC_U8 | AF_INET_U8) {
                messages.extend(route_messages(network, sequence, port));
            }
        }
        (RTM_GETLINK | RTM_GETADDR | RTM_GETROUTE, None) if dump => {}
        _ => {
            return alloc::vec![error_message(request, -(errno::EOPNOTSUPP as i32), port)];
        }
    }
    messages.push(message(
        NLMSG_DONE,
        NLM_F_MULTI,
        sequence,
        port,
        &0i32.to_ne_bytes(),
    ));
    datagrams(messages)
}

impl StreamOps for RouteSocket {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        let task = mytask().ok_or(StreamError::InvalidArgument)?;
        match self.next_datagram(&task, 0, false) {
            Ok(datagram) => {
                let count = datagram.len().min(buffer.len());
                buffer[..count].copy_from_slice(&datagram[..count]);
                Ok(count)
            }
            Err(error) if error == errno::EAGAIN => Err(StreamError::WouldBlock),
            Err(error) if error == errno::EINTR => Err(StreamError::Interrupted),
            Err(_) => Err(StreamError::IoError),
        }
    }
    fn write(&self, buffer: &[u8]) -> Result<usize, StreamError> {
        let _ = self.protocol;
        let task = mytask().ok_or(StreamError::InvalidArgument)?;
        self.handle_requests(&task, buffer);
        Ok(buffer.len())
    }
}
impl Selectable for RouteSocket {
    fn current_ready(&self, interest: ReadyInterest) -> ReadySet {
        let mut ready = ReadySet::none();
        ready.read = interest.read && !self.queue.lock().is_empty();
        ready.write = interest.write;
        ready
    }
    fn subscribe_readiness(
        &self,
        interest: ReadyInterest,
        waiter: &alloc::sync::Arc<crate::sync::Waker>,
    ) -> Option<alloc::vec::Vec<crate::sync::readiness::ReadinessRegistration>> {
        Some(if interest.read {
            alloc::vec![self.readable.subscribe_readiness(waiter)]
        } else {
            alloc::vec::Vec::new()
        })
    }
    fn wait_until_ready(
        &self,
        interest: ReadyInterest,
        trapframe: &mut Trapframe,
        timeout_ns: Option<u64>,
        _: u64,
    ) -> SelectWaitOutcome {
        let current = self.current_ready(interest);
        if current.read || current.write || !interest.read {
            return SelectWaitOutcome::Ready;
        }
        let Some(task) = mytask() else {
            return SelectWaitOutcome::Ready;
        };
        match self
            .readable
            .wait_with_timeout_result(task.get_id(), trapframe, timeout_ns)
        {
            WaitResult::Woken => SelectWaitOutcome::Ready,
            _ if self.current_ready(interest).read => SelectWaitOutcome::Ready,
            WaitResult::TimedOut => SelectWaitOutcome::TimedOut,
            WaitResult::Interrupted => SelectWaitOutcome::Interrupted,
        }
    }
    fn set_nonblocking(&self, value: bool) {
        self.nonblocking.store(value, Ordering::Release);
    }
    fn is_nonblocking(&self) -> bool {
        self.nonblocking.load(Ordering::Acquire)
    }
}
impl ControlOps for RouteSocket {}
impl MemoryMappingOps for RouteSocket {
    fn get_mapping_info(
        &self,
        _: usize,
        _: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        Err("netlink route socket is not memory mapped")
    }
}
impl FileObject for RouteSocket {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn seek(&self, _: SeekFrom) -> Result<u64, StreamError> {
        Err(StreamError::NotSupported)
    }
    fn metadata(&self) -> Result<FileMetadata, StreamError> {
        Ok(FileMetadata {
            file_type: FileType::Socket(crate::fs::SocketFileInfo { socket_id: 0 }),
            size: 0,
            permissions: FilePermission::Capabilities {
                read: true,
                write: false,
                execute: false,
            },
            created_time: 0,
            modified_time: 0,
            accessed_time: 0,
            file_id: 0,
            link_count: 1,
        })
    }
}

const SIOCGIFNAME: usize = 0x8910;
const SIOCGIFCONF: usize = 0x8912;
const SIOCGIFFLAGS: usize = 0x8913;
const SIOCGIFADDR: usize = 0x8915;
const SIOCGIFBRDADDR: usize = 0x8919;
const SIOCGIFNETMASK: usize = 0x891b;
const SIOCGIFMTU: usize = 0x8921;
const SIOCGIFHWADDR: usize = 0x8927;
const SIOCGIFINDEX: usize = 0x8933;
const SIOCGIFTXQLEN: usize = 0x8942;
/// `struct ifreq`: a 16-byte name, then a 24-byte union.
const IFREQ: usize = 40;

/// SIOCGIFCONF: an ifreq with its IPv4 address for each addressed link, in
/// `struct ifconf { int len; char *buf; }`. A null buffer asks for the length.
fn interface_list(task: &crate::task::Task, address: usize) -> Result<usize, usize> {
    let mut conf = [0u8; 16];
    copy_from_user(task, address, &mut conf).map_err(|_| errno::EFAULT)?;
    let capacity = i32::from_ne_bytes(conf[..4].try_into().unwrap()).max(0) as usize;
    let buffer = u64::from_ne_bytes(conf[8..16].try_into().unwrap()) as usize;
    let network = NetworkManager::current().ok_or(errno::ENODEV)?;
    let layer = ipv4(&network);
    let ip = layer.as_ref().and_then(|layer| {
        layer
            .as_any()
            .downcast_ref::<crate::network::ipv4::Ipv4Layer>()
    });
    let mut requests = Vec::new();
    for link in links(&network) {
        let Some(info) = ip.and_then(|ip| ip.get_primary_address_info(&link.name)) else {
            continue;
        };
        let mut request = [0u8; IFREQ];
        let name = link.name.as_bytes();
        request[..name.len().min(15)].copy_from_slice(&name[..name.len().min(15)]);
        request[16..18].copy_from_slice(&u16::from(AF_INET_U8).to_ne_bytes());
        request[20..24].copy_from_slice(&info.address.0);
        requests.push(request);
    }
    let length = if buffer == 0 {
        requests.len() * IFREQ
    } else {
        let fit = (capacity / IFREQ).min(requests.len());
        for (index, request) in requests[..fit].iter().enumerate() {
            copy_to_user(task, buffer + index * IFREQ, request).map_err(|_| errno::EFAULT)?;
        }
        fit * IFREQ
    };
    copy_to_user(task, address, &(length as i32).to_ne_bytes()).map_err(|_| errno::EFAULT)?;
    Ok(0)
}

fn link_flags(link: &Link) -> u32 {
    let mut flags = if link.loopback {
        IFF_LOOPBACK
    } else {
        IFF_BROADCAST | IFF_MULTICAST
    };
    if link.up {
        flags |= IFF_UP | IFF_RUNNING | IFF_LOWER_UP;
    }
    flags
}

/// The read-only interface ioctls on a socket, answered from the network
/// domain the caller is in. `None` for a request that is not one of them.
pub fn interface_ioctl(task: &crate::task::Task, request: usize, address: usize) -> Option<usize> {
    if request == SIOCGIFCONF {
        return Some(interface_list(task, address).unwrap_or_else(errno::to_result));
    }
    if !matches!(
        request,
        SIOCGIFNAME
            | SIOCGIFFLAGS
            | SIOCGIFADDR
            | SIOCGIFBRDADDR
            | SIOCGIFNETMASK
            | SIOCGIFMTU
            | SIOCGIFHWADDR
            | SIOCGIFINDEX
            | SIOCGIFTXQLEN
    ) {
        return None;
    }
    Some(
        (|| -> Result<usize, usize> {
            let mut request_bytes = [0u8; IFREQ];
            copy_from_user(task, address, &mut request_bytes).map_err(|_| errno::EFAULT)?;
            let network = NetworkManager::current().ok_or(errno::ENODEV)?;
            let links = links(&network);
            let link = if request == SIOCGIFNAME {
                let index = i32::from_ne_bytes(request_bytes[16..20].try_into().unwrap());
                links.iter().find(|link| link.index as i32 == index)
            } else {
                let end = request_bytes[..16]
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(16);
                let name =
                    core::str::from_utf8(&request_bytes[..end]).map_err(|_| errno::ENODEV)?;
                links.iter().find(|link| link.name == name)
            }
            .ok_or(errno::ENODEV)?;
            let mut answer = request_bytes;
            let int = |answer: &mut [u8; IFREQ], value: i32| {
                answer[16..20].copy_from_slice(&value.to_ne_bytes());
            };
            let inet = |answer: &mut [u8; IFREQ], address: [u8; 4]| {
                answer[16..32].fill(0);
                answer[16..18].copy_from_slice(&u16::from(AF_INET_U8).to_ne_bytes());
                answer[20..24].copy_from_slice(&address);
            };
            let primary = || {
                ipv4(&network).and_then(|layer| {
                    layer
                        .as_any()
                        .downcast_ref::<crate::network::ipv4::Ipv4Layer>()
                        .and_then(|ip| ip.get_primary_address_info(&link.name))
                })
            };
            match request {
                SIOCGIFNAME => {
                    answer[..16].fill(0);
                    let name = link.name.as_bytes();
                    answer[..name.len().min(15)].copy_from_slice(&name[..name.len().min(15)]);
                }
                SIOCGIFFLAGS => {
                    answer[16..18].copy_from_slice(&(link_flags(link) as u16).to_ne_bytes())
                }
                SIOCGIFINDEX => int(&mut answer, link.index as i32),
                SIOCGIFMTU => int(&mut answer, link.mtu as i32),
                SIOCGIFTXQLEN => int(&mut answer, 1000),
                SIOCGIFHWADDR => {
                    answer[16..32].fill(0);
                    let kind = if link.loopback {
                        ARPHRD_LOOPBACK
                    } else {
                        ARPHRD_ETHER
                    };
                    answer[16..18].copy_from_slice(&kind.to_ne_bytes());
                    answer[18..24].copy_from_slice(&link.mac);
                }
                SIOCGIFADDR => inet(
                    &mut answer,
                    primary().ok_or(errno::EADDRNOTAVAIL)?.address.0,
                ),
                SIOCGIFNETMASK => inet(
                    &mut answer,
                    primary().ok_or(errno::EADDRNOTAVAIL)?.netmask.0,
                ),
                SIOCGIFBRDADDR => {
                    let info = primary().ok_or(errno::EADDRNOTAVAIL)?;
                    let broadcast = info.broadcast.map(|b| b.0).unwrap_or_else(|| {
                        (u32::from_be_bytes(info.address.0) | !u32::from_be_bytes(info.netmask.0))
                            .to_be_bytes()
                    });
                    inet(&mut answer, broadcast)
                }
                _ => unreachable!(),
            }
            copy_to_user(task, address, &answer).map_err(|_| errno::EFAULT)?;
            Ok(0)
        })()
        .unwrap_or_else(errno::to_result),
    )
}

/// `/proc/net/dev` and `/proc/net/route` of the caller's network domain.
pub(crate) fn proc_net_text(path: &str) -> Option<String> {
    // Every stat and open of a synthetic path asks: answer the others
    // before gathering the links.
    if !path.starts_with("/proc/net/") {
        return None;
    }
    use core::fmt::Write;
    let network = NetworkManager::current()?;
    let links = links(&network);
    let mut text = String::new();
    match path {
        "/proc/net/dev" => {
            text.push_str(concat!(
                "Inter-|   Receive                                                |  Transmit\n",
                " face |bytes    packets errs drop fifo frame compressed multicast|bytes    ",
                "packets errs drop fifo colls carrier compressed\n",
            ));
            for link in &links {
                let stats = network.get_interface(&link.name)?.stats();
                let _ = writeln!(
                    text,
                    concat!(
                        "{:>6}: {:>7} {:>7} {:>4} {:>4}    0     0          0         0 ",
                        "{:>8} {:>7} {:>4} {:>4}    0     0       0          0",
                    ),
                    link.name,
                    stats.rx_bytes,
                    stats.rx_packets,
                    stats.errors,
                    stats.drops,
                    stats.tx_bytes,
                    stats.tx_packets,
                    0,
                    0
                );
            }
        }
        "/proc/net/route" => {
            text.push_str(
                "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n",
            );
            let layer = ipv4(&network)?;
            let ip = layer
                .as_any()
                .downcast_ref::<crate::network::ipv4::Ipv4Layer>()?;
            // Addresses print as the host-order word of network-order bytes.
            let hex = |address: [u8; 4]| u32::from_le_bytes(address);
            for route in ip.routes() {
                if !links.iter().any(|link| link.name == route.interface) {
                    continue;
                }
                // RTF_UP, and RTF_GATEWAY through a gateway.
                let flags = 1 | if route.gateway.is_some() { 2 } else { 0 };
                let _ = writeln!(
                    text,
                    "{}\t{:08X}\t{:08X}\t{:04X}\t0\t0\t{}\t{:08X}\t0\t0\t0",
                    route.interface,
                    hex(route.destination.0),
                    hex(route.gateway.map(|gateway| gateway.0).unwrap_or([0; 4])),
                    flags,
                    route.metric,
                    hex(route.netmask.0),
                );
            }
        }
        _ => return None,
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::ipv4::Ipv4Address;

    fn request(kind: u16, flags: u16, family: u8) -> Vec<u8> {
        let mut request = message(kind, flags | 1, 7, 0, &[family, 0, 0, 0]);
        request[12..16].copy_from_slice(&0u32.to_ne_bytes());
        request
    }

    /// The (type, body) of each message in `datagrams`.
    fn messages(datagrams: &[Vec<u8>]) -> Vec<(u16, Vec<u8>)> {
        let mut messages = Vec::new();
        for datagram in datagrams {
            let mut offset = 0;
            while offset < datagram.len() {
                let length =
                    u32::from_ne_bytes(datagram[offset..offset + 4].try_into().unwrap()) as usize;
                let kind = u16::from_ne_bytes(datagram[offset + 4..offset + 6].try_into().unwrap());
                // Every answer names the requester and its sequence.
                assert_eq!(
                    &datagram[offset + 8..offset + 16],
                    &[7, 0, 0, 0, 42, 0, 0, 0]
                );
                messages.push((kind, datagram[offset + 16..offset + length].to_vec()));
                offset += align(length);
            }
        }
        messages
    }

    /// The payload of attribute `kind` in `attributes`.
    fn find(attributes: &[u8], kind: u16) -> Option<Vec<u8>> {
        let mut offset = 0;
        while offset + 4 <= attributes.len() {
            let length =
                u16::from_ne_bytes(attributes[offset..offset + 2].try_into().unwrap()) as usize;
            let this = u16::from_ne_bytes(attributes[offset + 2..offset + 4].try_into().unwrap());
            if this == kind {
                return Some(attributes[offset + 4..offset + length].to_vec());
            }
            offset += align(length);
        }
        None
    }

    #[test_case]
    fn route_queries_report_links_addresses_and_routes() {
        let domain = NetworkManager::new_domain();
        let peer = NetworkManager::new_domain();
        let _pair = crate::network::veth::create_pair(&domain, "nltest0", &peer, "eth0").unwrap();
        crate::network::config::configure_interface_ipv4(
            &domain,
            "nltest0",
            Ipv4Address::new(10, 77, 0, 2),
            Ipv4Address::new(255, 255, 255, 0),
            Some(Ipv4Address::new(10, 77, 0, 1)),
            100,
            false,
        )
        .unwrap();

        let links = messages(&answer(
            Some(&domain),
            &request(RTM_GETLINK, NLM_F_DUMP, 0),
            42,
        ));
        assert_eq!(links.last().unwrap().0, NLMSG_DONE);
        let (kind, body) = links
            .iter()
            .find(|(kind, body)| {
                *kind == RTM_NEWLINK
                    && find(&body[16..], IFLA_IFNAME).as_deref() == Some(b"nltest0\0")
            })
            .expect("the link is listed");
        assert_eq!(*kind, RTM_NEWLINK);
        let index = i32::from_ne_bytes(body[4..8].try_into().unwrap());
        assert!(u32::from_ne_bytes(body[8..12].try_into().unwrap()) & IFF_UP != 0);

        // One link by index.
        let mut single = request(RTM_GETLINK, 0, 0);
        single.resize(32, 0);
        single[0..4].copy_from_slice(&32u32.to_ne_bytes());
        single[20..24].copy_from_slice(&index.to_ne_bytes());
        assert_eq!(
            messages(&answer(Some(&domain), &single, 42))[0].0,
            RTM_NEWLINK
        );

        let addresses = messages(&answer(
            Some(&domain),
            &request(RTM_GETADDR, NLM_F_DUMP, AF_INET_U8),
            42,
        ));
        let (_, address) = addresses
            .iter()
            .find(|(kind, _)| *kind == RTM_NEWADDR)
            .expect("the address is listed");
        assert_eq!(address[1], 24);
        assert_eq!(i32::from_ne_bytes(address[4..8].try_into().unwrap()), index);
        assert_eq!(find(&address[8..], IFA_LOCAL).unwrap(), [10, 77, 0, 2]);

        let routes = messages(&answer(
            Some(&domain),
            &request(RTM_GETROUTE, NLM_F_DUMP, AF_INET_U8),
            42,
        ));
        assert!(routes.iter().any(|(kind, body)| *kind == RTM_NEWROUTE
            && body[1] == 0
            && find(&body[12..], RTA_GATEWAY).as_deref() == Some(&[10, 77, 0, 1][..])));

        // IPv6 has nothing to report; changes are refused.
        let none = messages(&answer(
            Some(&domain),
            &request(RTM_GETADDR, NLM_F_DUMP, 10),
            42,
        ));
        assert_eq!(none.len(), 1);
        let refused = messages(&answer(Some(&domain), &request(RTM_NEWADDR, 0, 2), 42));
        assert_eq!(refused[0].0, NLMSG_ERROR);
        assert_eq!(
            i32::from_ne_bytes(refused[0].1[..4].try_into().unwrap()),
            -(errno::EOPNOTSUPP as i32)
        );
    }
}
