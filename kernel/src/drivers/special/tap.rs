//! The program's end of TAP links at `/dev/tap`.
//!
//! Each open is an endpoint of its own. It becomes the far end of a link with
//! [`SCTL_TAP_ATTACH`]; from then on, reads and writes move Ethernet frames.

use alloc::{string::String, sync::Arc, vec::Vec};
use core::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use scarlet_abi::network::{
    NetworkTapAttachV1, SCTL_TAP_ATTACH, SCTL_TAP_SET_HEADER_SIZE, SCTL_TAP_SET_PERSISTENT,
    TAP_ATTACH_VERSION_V1, TAP_HEADER_MAX, TAP_HEADER_MIN,
};

use crate::{
    device::{Device, DeviceType, char::CharDevice, manager::DeviceManager},
    network::{
        NetworkManager,
        tap::{self, AttachError, Offload, TapHandle},
    },
    object::capability::{
        ControlOps, MemoryMappingInfo, MemoryMappingOps, StreamError,
        selectable::{ReadyInterest, ReadySet, SelectWaitOutcome, Selectable},
    },
    shield::authorization::{Management, permits_management},
    sync::{IrqSpinLock, Waker, readiness::ReadinessRegistration, waker::WaitResult},
    task::mytask,
};

const SCTL_SET_NONBLOCKING: u32 = scarlet_abi::SCTL_SOCKET_SET_NONBLOCK;

/// Why an endpoint did not become a link's far end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapError {
    /// The caller may not manage its network, or has none.
    Denied,
    /// The endpoint is attached already.
    Attached,
    /// The link itself refuses.
    Link(AttachError),
}

/// One open of `/dev/tap`.
#[derive(Default)]
pub struct TapEndpoint {
    link: IrqSpinLock<Option<Arc<TapHandle>>>,
    header_size: AtomicUsize,
    nonblocking: AtomicBool,
}

impl TapEndpoint {
    /// The link that this endpoint is attached to.
    pub fn link(&self) -> Option<Arc<TapHandle>> {
        self.link.lock().clone()
    }

    /// Attach to the link `name` of the caller's network. See
    /// [`tap::attach`].
    pub fn attach(&self, name: &str) -> Result<Arc<TapHandle>, TapError> {
        if let Some(task) = mytask()
            && !permits_management(&task, Management::Network)
        {
            return Err(TapError::Denied);
        }
        let network = NetworkManager::current().ok_or(TapError::Denied)?;
        if self.link().is_some() {
            return Err(TapError::Attached);
        }
        let handle = Arc::new(tap::attach(&network, name).map_err(TapError::Link)?);
        let mut link = self.link.lock();
        if link.is_some() {
            drop(link);
            return Err(TapError::Attached);
        }
        *link = Some(handle.clone());
        Ok(handle)
    }

    /// Length of the header in front of each frame.
    pub fn header_size(&self) -> usize {
        self.header_size.load(Ordering::Relaxed)
    }

    /// Set the length of the header in front of each frame. See
    /// [`SCTL_TAP_SET_HEADER_SIZE`].
    pub fn set_header_size(&self, size: usize) -> Result<(), &'static str> {
        if size != 0 && !(TAP_HEADER_MIN..=TAP_HEADER_MAX).contains(&size) {
            return Err("tap: invalid header size");
        }
        self.header_size.store(size, Ordering::Relaxed);
        Ok(())
    }

    fn control_attach(&self, address: usize) -> Result<(), &'static str> {
        use crate::library::std::usercopy::{copy_from_user, copy_to_user};
        const SIZE: usize = core::mem::size_of::<NetworkTapAttachV1>();
        let task = mytask().ok_or("tap: no task")?;
        let mut bytes = [0u8; SIZE];
        copy_from_user(&task, address, &mut bytes).map_err(|_| "tap: bad address")?;
        // SAFETY: the record consists of integers only, and both have its size.
        let mut request: NetworkTapAttachV1 = unsafe { core::mem::transmute(bytes) };
        if request.version != TAP_ATTACH_VERSION_V1 || request.reserved != 0 {
            return Err("tap: unsupported request");
        }
        let name = request.interface_name().ok_or("tap: invalid name")?;
        let link = self.attach(name).map_err(|_| "tap: cannot attach")?;
        request.name = tap::name_field(link.name());
        // SAFETY: as above; the record has no padding.
        let bytes: [u8; SIZE] = unsafe { core::mem::transmute(request) };
        copy_to_user(&task, address, &bytes).map_err(|_| "tap: bad address")
    }

    fn read_ready(&self) -> bool {
        self.link().is_some_and(|link| link.has_frame())
    }

    fn take(&self, link: &TapHandle, buffer: &mut [u8]) -> Option<usize> {
        let frame = link.take_frame()?;
        let header = self.header_size().min(buffer.len());
        let (header, rest) = buffer.split_at_mut(header);
        header.fill(0);
        let length = frame.len.min(rest.len());
        rest[..length].copy_from_slice(&frame.as_slice()[..length]);
        Some(header.len() + length)
    }
}

impl Device for TapEndpoint {
    fn device_type(&self) -> DeviceType {
        DeviceType::Char
    }
    fn name(&self) -> &'static str {
        "tap"
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    fn as_char_device(&self) -> Option<&dyn CharDevice> {
        Some(self)
    }
}

impl CharDevice for TapEndpoint {
    fn read_byte(&self) -> Option<u8> {
        None
    }

    fn read(&self, buffer: &mut [u8]) -> usize {
        self.try_read(buffer).unwrap_or(0)
    }

    fn try_read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        let link = self.link().ok_or(StreamError::InvalidArgument)?;
        loop {
            if let Some(length) = self.take(&link, buffer) {
                return Ok(length);
            }
            if self.nonblocking.load(Ordering::Relaxed) {
                return Err(StreamError::WouldBlock);
            }
            let task = mytask().ok_or(StreamError::WouldBlock)?;
            let result = link.readable().wait_with_condition(
                task.get_id(),
                task.get_trapframe(),
                None,
                0,
                || link.has_frame(),
            );
            if result == WaitResult::Interrupted && !link.has_frame() {
                return Err(StreamError::Interrupted);
            }
        }
    }

    fn try_read_at(&self, _position: u64, buffer: &mut [u8]) -> Result<usize, StreamError> {
        self.try_read(buffer)
    }

    fn write_byte(&self, _byte: u8) -> Result<(), &'static str> {
        Err("tap: write a complete frame")
    }

    fn write(&self, buffer: &[u8]) -> Result<usize, &'static str> {
        let link = self.link().ok_or("tap: not attached")?;
        let header = self.header_size();
        let offload = match header {
            0 => Offload::default(),
            _ => Offload::from_virtio_header(buffer)?,
        };
        let frame = buffer.get(header..).ok_or("tap: short header")?;
        link.submit_frame(frame, &offload)?;
        Ok(buffer.len())
    }

    fn can_read(&self) -> bool {
        self.read_ready()
    }

    fn can_write(&self) -> bool {
        self.link().is_some()
    }
}

impl ControlOps for TapEndpoint {
    fn control(&self, command: u32, arg: usize) -> Result<i32, &'static str> {
        match command {
            SCTL_TAP_ATTACH => self.control_attach(arg)?,
            SCTL_TAP_SET_PERSISTENT => {
                let link = self.link().ok_or("tap: not attached")?;
                match arg {
                    0 | 1 => link.set_persistent(arg == 1),
                    _ => return Err("tap: invalid argument"),
                }
            }
            SCTL_TAP_SET_HEADER_SIZE => self.set_header_size(arg)?,
            SCTL_SET_NONBLOCKING => self.set_nonblocking(arg != 0),
            _ => return Err("tap: unknown control"),
        }
        Ok(0)
    }
}

impl MemoryMappingOps for TapEndpoint {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<MemoryMappingInfo, &'static str> {
        Err("tap: memory mapping unsupported")
    }
    fn supports_mmap(&self) -> bool {
        false
    }
}

impl Selectable for TapEndpoint {
    fn current_ready(&self, interest: ReadyInterest) -> ReadySet {
        let mut set = ReadySet::none();
        set.read = interest.read && self.read_ready();
        // The network drops what it cannot take, so a write never waits.
        set.write = interest.write && self.link().is_some();
        set
    }

    fn subscribe_readiness(
        &self,
        interest: ReadyInterest,
        waiter: &Arc<Waker>,
    ) -> Option<Vec<ReadinessRegistration>> {
        let mut registrations = Vec::new();
        if interest.read
            && let Some(link) = self.link()
        {
            registrations.push(link.readable().subscribe_readiness(waiter));
        }
        Some(registrations)
    }

    fn wait_until_ready(
        &self,
        interest: ReadyInterest,
        trapframe: &mut crate::arch::Trapframe,
        timeout_ns: Option<u64>,
        min_wait_ns: u64,
    ) -> SelectWaitOutcome {
        let ready = || {
            let ready = self.current_ready(interest);
            ready.read || ready.write
        };
        let (Some(link), Some(task)) = (self.link(), mytask()) else {
            return SelectWaitOutcome::Ready;
        };
        if ready() {
            return SelectWaitOutcome::Ready;
        }
        match link.readable().wait_with_condition(
            task.get_id(),
            trapframe,
            timeout_ns,
            min_wait_ns,
            ready,
        ) {
            WaitResult::Woken => SelectWaitOutcome::Ready,
            WaitResult::TimedOut => SelectWaitOutcome::TimedOut,
            WaitResult::Interrupted => SelectWaitOutcome::Interrupted,
        }
    }

    fn set_nonblocking(&self, enabled: bool) {
        self.nonblocking.store(enabled, Ordering::Relaxed);
    }

    fn is_nonblocking(&self) -> bool {
        self.nonblocking.load(Ordering::Relaxed)
    }
}

/// The registered device. It only opens endpoints.
struct TapDevice;

impl Device for TapDevice {
    fn open(self: Arc<Self>) -> Result<Arc<dyn Device>, &'static str> {
        Ok(Arc::new(TapEndpoint::default()))
    }
    fn device_type(&self) -> DeviceType {
        DeviceType::Char
    }
    fn name(&self) -> &'static str {
        "tap"
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

impl ControlOps for TapDevice {}

impl MemoryMappingOps for TapDevice {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<MemoryMappingInfo, &'static str> {
        Err("tap: memory mapping unsupported")
    }
    fn supports_mmap(&self) -> bool {
        false
    }
}

impl Selectable for TapDevice {
    fn wait_until_ready(
        &self,
        _interest: ReadyInterest,
        _trapframe: &mut crate::arch::Trapframe,
        _timeout_ns: Option<u64>,
        _min_wait_ns: u64,
    ) -> SelectWaitOutcome {
        SelectWaitOutcome::Ready
    }
}

fn register() {
    DeviceManager::get_manager()
        .register_device_with_name(String::from("tap"), Arc::new(TapDevice));
}
crate::driver_initcall!(register);

#[cfg(test)]
mod tests {
    use super::*;

    fn arp_request() -> Vec<u8> {
        let mut frame = alloc::vec![0xffu8; 42];
        frame[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
        frame[12..14].copy_from_slice(&[0x08, 0x06]);
        frame
    }

    #[test_case]
    fn an_endpoint_moves_frames_behind_its_header() {
        let network = NetworkManager::new_domain();
        let endpoint = TapEndpoint::default();
        endpoint.set_nonblocking(true);
        let mut buffer = [0xaau8; 128];
        assert!(endpoint.try_read(&mut buffer).is_err());
        assert!(endpoint.write(&arp_request()).is_err());

        *endpoint.link.lock() = Some(Arc::new(tap::attach(&network, "tapdev0").unwrap()));
        assert!(matches!(
            endpoint.try_read(&mut buffer),
            Err(StreamError::WouldBlock)
        ));
        assert!(endpoint.set_header_size(9).is_err());
        assert!(endpoint.set_header_size(65).is_err());
        endpoint.set_header_size(12).unwrap();

        let link = network.get_interface("tapdev0").unwrap();
        let send = |length| {
            let frame = crate::device::network::DevicePacket::with_data(alloc::vec![7; length]);
            link.send(frame).unwrap();
        };
        send(60);
        let ready = endpoint.current_ready(ReadyInterest::read());
        assert!(ready.read && !ready.write);
        assert_eq!(endpoint.try_read(&mut buffer).unwrap(), 72);
        assert_eq!(buffer[..12], [0; 12]);
        assert_eq!(buffer[12..72], [7; 60]);
        // A frame that does not fit is cut, and gone.
        send(60);
        assert_eq!(endpoint.try_read(&mut buffer[..20]).unwrap(), 20);
        assert!(!endpoint.can_read());

        let mut packet = alloc::vec![0u8; 12];
        assert!(endpoint.write(&packet[..5]).is_err());
        packet.extend_from_slice(&arp_request());
        assert_eq!(endpoint.write(&packet), Ok(packet.len()));
    }
}
