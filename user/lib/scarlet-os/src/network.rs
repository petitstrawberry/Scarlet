//! Scarlet Native network configuration APIs.

extern crate alloc;

use alloc::vec::Vec;
use scarlet_sys::{Syscall, syscall1, syscall2};

use crate::handle::HandleError;

const NETWORK_CONFIGURE_HAS_GATEWAY: u32 = 1 << 0;
const NETWORK_CONFIGURE_MAKE_DEFAULT: u32 = 1 << 1;

/// An IPv4 address represented as four network-order octets.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipv4Address(pub [u8; 4]);

impl Ipv4Address {
    /// Construct an IPv4 address from four octets.
    ///
    /// # Arguments
    ///
    /// * `a` - First octet.
    /// * `b` - Second octet.
    /// * `c` - Third octet.
    /// * `d` - Fourth octet.
    ///
    /// # Returns
    ///
    /// The corresponding IPv4 address.
    pub const fn new(a: u8, b: u8, c: u8, d: u8) -> Self {
        Self([a, b, c, d])
    }
}

use scarlet_abi::RawNetworkConfigureIpv4Request as NetworkConfigureIpv4Request;

/// IPv4 configuration and link identity for one network interface.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct NetworkInterfaceConfig {
    /// NUL-padded interface name.
    pub name: [u8; 32],
    /// Primary IPv4 address.
    pub ip_address: [u8; 4],
    /// Netmask associated with the primary address.
    pub netmask: [u8; 4],
    /// Default gateway installed for this interface.
    pub gateway: [u8; 4],
    /// Link-layer MAC address.
    pub mac_address: [u8; 6],
    /// One when `ip_address` and `netmask` are configured.
    pub ip_set: u8,
    /// One when a default gateway is installed.
    pub gateway_set: u8,
    /// One when this is the preferred interface for unbound sockets.
    pub is_default: u8,
    reserved: [u8; 3],
    /// Default route metric, or zero when no default route is installed.
    pub metric: u32,
}

const _: [(); 60] = [(); core::mem::size_of::<NetworkInterfaceConfig>()];

impl NetworkInterfaceConfig {
    /// Get the interface name stored in this record.
    ///
    /// # Returns
    ///
    /// The UTF-8 interface name, or `None` if the kernel returned invalid UTF-8.
    pub fn interface_name(&self) -> Option<&str> {
        let end = self
            .name
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(self.name.len());
        core::str::from_utf8(&self.name[..end]).ok()
    }
}

/// Configure all IPv4 routing properties of one interface.
///
/// # Arguments
///
/// * `name` - Interface name to configure.
/// * `address` - Primary IPv4 address.
/// * `netmask` - Contiguous IPv4 network mask.
/// * `gateway` - Optional default gateway for this interface.
/// * `metric` - Default route metric; lower values are preferred.
/// * `make_default` - Whether unbound sockets should prefer this interface.
///
/// # Returns
///
/// `Ok(())` when the complete configuration is accepted by the kernel, or a
/// [`HandleError`] when validation or installation fails.
pub fn configure_interface_ipv4(
    name: &str,
    address: Ipv4Address,
    netmask: Ipv4Address,
    gateway: Option<Ipv4Address>,
    metric: u32,
    make_default: bool,
) -> Result<(), HandleError> {
    if name.is_empty() {
        return Err(HandleError::InvalidParameter);
    }

    let mut flags = 0;
    if gateway.is_some() {
        flags |= NETWORK_CONFIGURE_HAS_GATEWAY;
    }
    if make_default {
        flags |= NETWORK_CONFIGURE_MAKE_DEFAULT;
    }
    let request = NetworkConfigureIpv4Request {
        iface_ptr: name.as_ptr() as usize,
        iface_len: name.len(),
        address: address.0,
        netmask: netmask.0,
        gateway: gateway.map_or([0; 4], |value| value.0),
        flags,
        metric,
    };
    // SAFETY: request has the fixed network ABI layout and remains immutably borrowed until return.
    let result = unsafe {
        syscall1(
            Syscall::NetworkConfigureIpv4,
            &request as *const NetworkConfigureIpv4Request as usize,
        )
    };
    HandleError::from_syscall_result(result).map(|_| ())
}

/// Remove an interface's IPv4 address and routes.
///
/// # Arguments
///
/// * `name` - Interface name to clear.
///
/// # Returns
///
/// `Ok(())` once the configuration is removed, or a [`HandleError`].
pub fn clear_interface_ipv4(name: &str) -> Result<(), HandleError> {
    if name.is_empty() {
        return Err(HandleError::InvalidParameter);
    }
    // SAFETY: the name is borrowed for the synchronous call.
    let result = unsafe {
        syscall2(
            Syscall::NetworkClearIpv4,
            name.as_ptr() as usize,
            name.len(),
        )
    };
    HandleError::from_syscall_result(result).map(|_| ())
}

/// List per-interface IPv4 configuration records.
///
/// # Returns
///
/// A record for every interface reported by the kernel, or a [`HandleError`]
/// if the query fails.
pub fn list_interface_configs() -> Result<Vec<NetworkInterfaceConfig>, HandleError> {
    const MAX_INTERFACES: usize = 32;
    let mut records = [NetworkInterfaceConfig {
        name: [0; 32],
        ip_address: [0; 4],
        netmask: [0; 4],
        gateway: [0; 4],
        mac_address: [0; 6],
        ip_set: 0,
        gateway_set: 0,
        is_default: 0,
        reserved: [0; 3],
        metric: 0,
    }; MAX_INTERFACES];
    // SAFETY: records is exclusive output storage for exactly the supplied element count.
    let result = unsafe {
        syscall2(
            Syscall::NetworkListInterfacesV2,
            records.as_mut_ptr() as usize,
            records.len(),
        )
    };
    HandleError::from_syscall_result(result)?;

    let count = result.min(records.len());
    Ok(records[..count].to_vec())
}

pub use scarlet_abi::network::{
    NetworkForwardingConfigureV1, NetworkLinkInfoV1, NetworkReadLinkStatisticsV1,
    NetworkTrafficConfigureV1, NetworkUpdateIpv4V1,
};

fn network_syscall_status(result: usize) -> Result<(), HandleError> {
    if result == 0 {
        return Ok(());
    }
    if result == usize::MAX {
        return Err(HandleError::SystemError(-1));
    }
    if result > isize::MAX as usize {
        let errno = -(result as isize) as i32;
        return Err(HandleError::SystemError(errno));
    }
    Err(HandleError::SystemError(-1))
}

/// Query native packet-meter support without altering traffic policy.
pub fn traffic_capabilities() -> Result<u64, HandleError> {
    let request = NetworkTrafficConfigureV1 {
        version: scarlet_abi::network::TRAFFIC_CONFIGURE_VERSION_V1,
        operation: scarlet_abi::network::TRAFFIC_CONFIGURE_QUERY,
        ..Default::default()
    };
    // SAFETY: request remains initialized and borrowed for the synchronous call.
    let result = unsafe {
        syscall1(
            Syscall::NetworkTrafficConfigureV1,
            &request as *const _ as usize,
        )
    };
    HandleError::from_syscall_result(result).map(|mask| mask as u64)
}

/// Apply a named native packet-meter operation.
pub fn configure_traffic(request: &NetworkTrafficConfigureV1) -> Result<(), HandleError> {
    // SAFETY: request is fully initialized and remains borrowed through the call.
    let result = unsafe {
        syscall1(
            Syscall::NetworkTrafficConfigureV1,
            request as *const NetworkTrafficConfigureV1 as usize,
        )
    };
    HandleError::from_syscall_result(result).map(|_| ())
}

/// Apply an IPv4 forwarding or masquerade operation to the caller's network.
pub fn configure_forwarding(
    request: &scarlet_abi::network::NetworkForwardingConfigureV1,
) -> Result<(), HandleError> {
    // SAFETY: request is fully initialized and remains borrowed through the call.
    let result = unsafe {
        syscall1(
            Syscall::NetworkForwardingConfigureV1,
            request as *const scarlet_abi::network::NetworkForwardingConfigureV1 as usize,
        )
    };
    HandleError::from_syscall_result(result).map(|_| ())
}

/// The far end of a TAP link: an Ethernet link of the caller's network whose
/// frames a program exchanges through a handle.
pub struct Tap {
    handle: crate::Handle,
    name: alloc::string::String,
}

impl Tap {
    /// Create the link `name`, or attach to it if it is persistent. For an empty
    /// name, or a `%d` at its end, the kernel picks a free number.
    ///
    /// The link is up until the last duplicate of the handle is closed, and then
    /// goes away unless it is persistent.
    pub fn attach(name: &str) -> Result<Self, HandleError> {
        const READ_WRITE: usize = 2;
        let handle = crate::Handle::open("/dev/tap", READ_WRITE)?;
        let mut request = scarlet_abi::network::NetworkTapAttachV1::new(name)
            .ok_or(HandleError::InvalidParameter)?;
        // SAFETY: the control reads and writes one initialized record, which is
        // exclusively borrowed until it returns.
        unsafe {
            handle.control(
                scarlet_abi::network::SCTL_TAP_ATTACH,
                &mut request as *mut scarlet_abi::network::NetworkTapAttachV1 as usize,
            )
        }?;
        let name = request.interface_name().unwrap_or(name).into();
        Ok(Self { handle, name })
    }

    /// The name of the link.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Reads take one frame each, and writes send one.
    pub fn handle(&self) -> &crate::Handle {
        &self.handle
    }

    /// Choose whether the link stays when the handle is closed.
    pub fn set_persistent(&self, persistent: bool) -> Result<(), HandleError> {
        // SAFETY: the argument of this control is a scalar.
        unsafe {
            self.handle.control(
                scarlet_abi::network::SCTL_TAP_SET_PERSISTENT,
                usize::from(persistent),
            )
        }
        .map(|_| ())
    }

    /// Put a header of `size` bytes in front of each frame. See
    /// [`scarlet_abi::network::SCTL_TAP_SET_HEADER_SIZE`].
    pub fn set_header_size(&self, size: usize) -> Result<(), HandleError> {
        // SAFETY: the argument of this control is a scalar.
        unsafe {
            self.handle
                .control(scarlet_abi::network::SCTL_TAP_SET_HEADER_SIZE, size)
        }
        .map(|_| ())
    }
}

/// Return a complete link snapshot, retrying if devices were added during sizing.
pub fn list_links() -> Result<Vec<NetworkLinkInfoV1>, HandleError> {
    let mut records = alloc::vec![NetworkLinkInfoV1::default(); 8];
    for _ in 0..4 {
        // SAFETY: records is exclusive output storage for the indicated count.
        let result = unsafe {
            syscall2(
                Syscall::NetworkListLinksV1,
                records.as_mut_ptr() as usize,
                records.len(),
            )
        };
        HandleError::from_syscall_result(result)?;
        let count = result;
        if count <= records.len() {
            records.truncate(count);
            return Ok(records);
        }
        if count > 4096 {
            return Err(HandleError::InvalidParameter);
        }
        records.resize(count, NetworkLinkInfoV1::default());
    }
    Err(HandleError::InvalidParameter)
}

/// Read exact link-layer RX/TX packet and byte counters for one 920 snapshot.
/// Native `EINVAL`, `ENODEV`, `EAGAIN` and `EFAULT` are retained as
/// [`HandleError::SystemError`] values so callers can retry only stale links.
pub fn read_link_statistics(
    link: &NetworkLinkInfoV1,
) -> Result<NetworkReadLinkStatisticsV1, HandleError> {
    let mut record = NetworkReadLinkStatisticsV1::query(link.id, link.generation);
    // SAFETY: record has the fixed request/output layout and remains exclusive
    // and initialized for the synchronous call.
    let result = unsafe {
        syscall2(
            Syscall::NetworkReadLinkStatisticsV1,
            &mut record as *mut NetworkReadLinkStatisticsV1 as usize,
            scarlet_abi::network::LINK_STATISTICS_SIZE_V1 as usize,
        )
    };
    network_syscall_status(result)?;
    Ok(record)
}

/// Apply or clear IPv4 configuration only if this link incarnation still exists.
pub fn update_link_ipv4(request: &NetworkUpdateIpv4V1) -> Result<(), HandleError> {
    // SAFETY: request is a fully initialized fixed-layout record borrowed until return.
    let result = unsafe {
        syscall1(
            Syscall::NetworkUpdateIpv4V1,
            request as *const NetworkUpdateIpv4V1 as usize,
        )
    };
    HandleError::from_syscall_result(result).map(|_| ())
}
