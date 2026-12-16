//! Linux socket entry points without the kernel `network` feature.
//!
//! Socket syscalls keep their Linux syscall numbers and return a deterministic
//! `ENOSYS` after advancing the user PC, instead of failing as unknown calls.
//! Netlink route queries and uevent socket objects are absent; the view-based
//! device visibility predicate remains available because `/dev` discovery uses
//! it independently of network sockets.

use super::{LinuxAbi, errno};
use crate::arch::Trapframe;

fn enosys(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
    let _ = abi;
    if let Some(task) = crate::task::mytask() {
        trapframe.increment_pc_next(&task);
    }
    errno::to_result(errno::ENOSYS)
}

macro_rules! disabled_socket_syscalls {
    ($($name:ident),* $(,)?) => {
        $(
            pub fn $name(abi: &mut LinuxAbi, trapframe: &mut Trapframe) -> usize {
                enosys(abi, trapframe)
            }
        )*
    };
}

disabled_socket_syscalls!(
    sys_socket,
    sys_bind,
    sys_listen,
    sys_accept,
    sys_accept4,
    sys_connect,
    sys_getsockname,
    sys_getpeername,
    sys_getsockopt,
    sys_setsockopt,
    sys_sendmsg,
    sys_sendmmsg,
    sys_recvmsg,
    sys_sendto,
    sys_recvfrom,
    sys_socketpair,
    sys_shutdown,
);

pub(crate) mod netlink {
    use crate::object::KernelObject;
    use crate::task::Task;

    pub struct RouteSocket;

    pub fn from_object(_object: &KernelObject) -> Option<&RouteSocket> {
        None
    }

    pub fn interface_ioctl(_task: &Task, _request: usize, _address: usize) -> Option<usize> {
        None
    }

    pub(crate) fn proc_net_text(_path: &str) -> Option<alloc::string::String> {
        None
    }
}

pub(crate) mod uevent {
    use crate::device::lifecycle::Endpoint;
    use alloc::format;
    use crate::fs::{FileType, vfs_v2::VfsManager};

    /// Same view filtering as the network-enabled uevent adapter. Device
    /// discovery uses this predicate for `/dev` visibility, not for sockets.
    pub fn visible(view: &VfsManager, endpoint: &Endpoint) -> bool {
        if endpoint.name.is_empty()
            || endpoint.name.contains('/')
            || matches!(endpoint.name.as_str(), "." | "..")
        {
            return false;
        }
        view.resolve_path(&format!("/dev/{}", endpoint.name))
            .ok()
            .and_then(|(entry, _)| entry.node().metadata().ok())
            .is_some_and(|metadata| {
                matches!(
                    metadata.file_type,
                    FileType::CharDevice(info) | FileType::BlockDevice(info)
                        if info.device_id == endpoint.id && info.device_type == endpoint.kind
                )
            })
    }
}
