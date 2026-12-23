//! Linux `/dev/net/tun` over the native TAP endpoint at `/dev/tap`.
//!
//! Only Ethernet links without packet information are offered (`IFF_TAP` with
//! `IFF_NO_PI`), with one queue. Layouts and numbers: Linux v6.1
//! include/uapi/linux/if_tun.h.

use crate::abi::linux::generic::errno;
use crate::drivers::special::tap::{TapEndpoint, TapError};
use crate::fs::vfs_v2::{core::VfsFileObject, drivers::devfs::DevFileObject};
use crate::library::std::usercopy::{copy_from_user, copy_to_user};
use crate::network::tap::{AttachError, field_name, name_field};
use crate::object::KernelObject;
use crate::task::Task;

/// Where Linux programs expect the device.
pub const PATH: &str = "/dev/net/tun";
/// Where it is.
pub const NATIVE_PATH: &str = "/dev/tap";

const TUNSETNOCSUM: u32 = 0x4004_54c8;
const TUNSETDEBUG: u32 = 0x4004_54c9;
const TUNSETIFF: u32 = 0x4004_54ca;
const TUNSETPERSIST: u32 = 0x4004_54cb;
const TUNSETOWNER: u32 = 0x4004_54cc;
const TUNSETGROUP: u32 = 0x4004_54ce;
const TUNGETFEATURES: u32 = 0x8004_54cf;
const TUNSETOFFLOAD: u32 = 0x4004_54d0;
const TUNGETIFF: u32 = 0x8004_54d2;
const TUNGETSNDBUF: u32 = 0x8004_54d3;
const TUNSETSNDBUF: u32 = 0x4004_54d4;
const TUNGETVNETHDRSZ: u32 = 0x8004_54d7;
const TUNSETVNETHDRSZ: u32 = 0x4004_54d8;
const TUNSETVNETLE: u32 = 0x4004_54dc;
const TUNGETVNETLE: u32 = 0x8004_54dd;

const IFF_TAP: u16 = 0x0002;
const IFF_PERSIST: u16 = 0x0800;
const IFF_NO_PI: u16 = 0x1000;
const IFF_ONE_QUEUE: u16 = 0x2000;
const IFF_VNET_HDR: u16 = 0x4000;
const IFF_TUN_EXCL: u16 = 0x8000;
const FEATURES: u16 = IFF_TAP | IFF_NO_PI | IFF_ONE_QUEUE | IFF_VNET_HDR;

/// Checksum, TCPv4, TCPv6 and ECN: what a program may offer to receive.
const TUN_OFFLOADS: usize = 0x0f;

/// `struct virtio_net_hdr` without the fields of newer versions.
const DEFAULT_HEADER: usize = 10;

const IFNAMSIZ: usize = 16;
/// `struct ifreq`: the name, then a union that starts with the flags.
const IFREQ: usize = 40;

/// The endpoint behind a file, if that is what the file is.
fn endpoint(object: &KernelObject) -> Option<&TapEndpoint> {
    let file = object.as_file()?.as_any();
    let file = match file.downcast_ref::<VfsFileObject>() {
        Some(file) => file.inner().as_any(),
        None => file,
    };
    file.downcast_ref::<DevFileObject>()?
        .device()?
        .as_any()
        .downcast_ref::<TapEndpoint>()
}

/// Handle an ioctl. `None` if `object` is no TAP endpoint, or the request is
/// one that every file has.
pub fn ioctl(object: &KernelObject, task: &Task, request: u32, arg: usize) -> Option<usize> {
    if (request >> 8) as u8 != b'T' || request >> 16 & 0xff != 4 {
        return None;
    }
    let endpoint = endpoint(object)?;
    Some(handle(endpoint, task, request, arg).unwrap_or_else(errno::to_result))
}

fn handle(endpoint: &TapEndpoint, task: &Task, request: u32, arg: usize) -> Result<usize, usize> {
    let read_int = || -> Result<i32, usize> {
        let mut bytes = [0u8; 4];
        copy_from_user(task, arg, &mut bytes).map_err(|_| errno::EFAULT)?;
        Ok(i32::from_ne_bytes(bytes))
    };
    let write_int = |value: i32| -> Result<usize, usize> {
        copy_to_user(task, arg, &value.to_ne_bytes()).map_err(|_| errno::EFAULT)?;
        Ok(0)
    };
    let link = || endpoint.link().ok_or(errno::EBADFD);
    match request {
        TUNGETFEATURES => write_int(FEATURES.into()),
        TUNSETIFF => attach(endpoint, task, arg),
        TUNGETIFF => {
            let link = link()?;
            let mut flags = IFF_TAP | IFF_NO_PI;
            if endpoint.header_size() != 0 {
                flags |= IFF_VNET_HDR;
            }
            if link.is_persistent() {
                flags |= IFF_PERSIST;
            }
            let mut ifreq = [0u8; IFREQ];
            ifreq[..IFNAMSIZ].copy_from_slice(&name_field::<IFNAMSIZ>(link.name()));
            ifreq[IFNAMSIZ..IFNAMSIZ + 2].copy_from_slice(&flags.to_ne_bytes());
            copy_to_user(task, arg, &ifreq).map_err(|_| errno::EFAULT)?;
            Ok(0)
        }
        TUNSETPERSIST => {
            link()?.set_persistent(arg != 0);
            Ok(0)
        }
        // Attaching takes the right to manage the network, whoever the owner is.
        TUNSETOWNER | TUNSETGROUP | TUNSETNOCSUM | TUNSETDEBUG => link().map(|_| 0),
        // Frames are always complete, so none of this is ever used.
        TUNSETOFFLOAD if arg & !TUN_OFFLOADS == 0 => link().map(|_| 0),
        // The send buffer is the ingress queue, which all links share.
        TUNSETSNDBUF => match read_int()? {
            size if size > 0 => link().map(|_| 0),
            _ => Err(errno::EINVAL),
        },
        TUNGETSNDBUF => {
            link()?;
            write_int(i32::MAX)
        }
        TUNGETVNETHDRSZ => {
            link()?;
            write_int(match endpoint.header_size() {
                0 => DEFAULT_HEADER as i32,
                size => size as i32,
            })
        }
        TUNSETVNETHDRSZ => {
            link()?;
            let size = usize::try_from(read_int()?).map_err(|_| errno::EINVAL)?;
            // Without IFF_VNET_HDR there is no header, whatever its size.
            if size < DEFAULT_HEADER {
                return Err(errno::EINVAL);
            }
            if endpoint.header_size() != 0 {
                endpoint.set_header_size(size).map_err(|_| errno::EINVAL)?;
            }
            Ok(0)
        }
        TUNGETVNETLE => write_int(1),
        TUNSETVNETLE if read_int()? != 0 => Ok(0),
        _ => Err(errno::EINVAL),
    }
}

fn attach(endpoint: &TapEndpoint, task: &Task, address: usize) -> Result<usize, usize> {
    let mut ifreq = [0u8; IFREQ];
    copy_from_user(task, address, &mut ifreq).map_err(|_| errno::EFAULT)?;
    let flags = u16::from_ne_bytes([ifreq[IFNAMSIZ], ifreq[IFNAMSIZ + 1]]);
    if flags & (IFF_TAP | IFF_NO_PI) != IFF_TAP | IFF_NO_PI
        || flags & !(FEATURES | IFF_TUN_EXCL) != 0
    {
        return Err(errno::EINVAL);
    }
    // Linux ends the name itself.
    ifreq[IFNAMSIZ - 1] = 0;
    let name = field_name(&ifreq[..IFNAMSIZ]).ok_or(errno::EINVAL)?;
    if flags & IFF_TUN_EXCL != 0
        && crate::network::NetworkManager::current()
            .is_some_and(|network| network.get_interface(&name).is_some())
    {
        return Err(errno::EBUSY);
    }
    let link = endpoint.attach(&name).map_err(|error| match error {
        TapError::Denied => errno::EPERM,
        TapError::Link(AttachError::Busy) => errno::EBUSY,
        TapError::Attached | TapError::Link(_) => errno::EINVAL,
    })?;
    let header = if flags & IFF_VNET_HDR != 0 {
        DEFAULT_HEADER
    } else {
        0
    };
    endpoint
        .set_header_size(header)
        .map_err(|_| errno::EINVAL)?;
    ifreq[..IFNAMSIZ].copy_from_slice(&name_field::<IFNAMSIZ>(link.name()));
    copy_to_user(task, address, &ifreq).map_err(|_| errno::EFAULT)?;
    Ok(0)
}
