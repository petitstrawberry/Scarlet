//! A network device whose cable is a TAP link of the host.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use scarlet_os::network::Tap;
use scarlet_os::poll::{POLLIN, PollHandle, poll};
use scarlet_std::fs::File;
use scarlet_std::sync::Mutex;
use scarlet_std::{println, thread};

use super::{Broken, Chain, VirtioDevice, VirtioMmio};

const RECEIVE: usize = 0;

const FEATURE_CHECKSUM: u64 = 1 << 0;
const FEATURE_MTU: u64 = 1 << 3;
const FEATURE_MAC: u64 = 1 << 5;
const FEATURE_HOST_TSO4: u64 = 1 << 11;
const FEATURE_HOST_TSO6: u64 = 1 << 12;
const FEATURE_HOST_ECN: u64 = 1 << 13;

const MTU: u16 = 1500;
/// In front of each frame, here as in the TAP link.
const HEADER: usize = 12;
/// Where the header has the number of buffers that a frame takes.
const HEADER_BUFFERS: usize = 10;
/// The longest frame that comes from the link: the MTU, and a VLAN tag.
const RECEIVE_MAX: usize = HEADER + 14 + 4 + MTU as usize;
/// The longest one that the guest sends, for the host to split.
const TRANSMIT_MAX: usize = HEADER + 14 + 65535;

pub struct Net {
    tap: Tap,
    mac: [u8; 6],
    /// A frame that waits for a buffer of the guest, with its header.
    pending: Mutex<Option<Vec<u8>>>,
}

impl Net {
    /// Connect to the TAP link `link`, creating it if there is none.
    pub fn attach(link: &str, mac: Option<[u8; 6]>) -> Result<Self, String> {
        let tap = Tap::attach(link)
            .map_err(|error| format!("cannot attach to the link {}: {:?}", link, error))?;
        tap.set_header_size(HEADER)
            .and_then(|()| tap.handle().set_nonblocking(true))
            .map_err(|error| format!("cannot use the link {}: {:?}", link, error))?;
        let mac = mac
            .or_else(random_mac)
            .ok_or("there is no random address")?;
        println!("[ushv] network device on {}", tap.name());
        Ok(Self {
            tap,
            mac,
            pending: Mutex::new(None),
        })
    }

    /// Take the next frame from the link, if there is one.
    fn fetch(&self) -> Option<Vec<u8>> {
        let mut frame = alloc::vec![0; RECEIVE_MAX];
        let length = self.tap.handle().as_stream().ok()?.read(&mut frame).ok()?;
        frame.truncate(length);
        frame
            .get_mut(HEADER_BUFFERS..HEADER)?
            .copy_from_slice(&1u16.to_le_bytes());
        Some(frame)
    }
}

/// An address that nobody else on the link has, most likely.
fn random_mac() -> Option<[u8; 6]> {
    // The prefix that virtual machines commonly have, which is locally
    // administered.
    let mut mac = [0x52, 0x54, 0, 0, 0, 0];
    let count = File::open("/dev/random").ok()?.read(&mut mac[2..]).ok()?;
    (count == 4).then_some(mac)
}

/// Pass the frames of the link on to the guest, forever.
pub fn receive(device: &VirtioMmio<Net>) {
    const SHORT: Duration = Duration::from_millis(1);
    const LONG: Duration = Duration::from_millis(16);
    let net = device.device();
    loop {
        let handle = net.tap.handle().as_raw() as u32;
        if poll(&mut [PollHandle::new(handle, POLLIN)], -1).is_err() {
            thread::sleep(LONG);
        }
        device.process(RECEIVE);
        // The guest has no buffer. It gets the frame when it adds one, and the
        // link keeps the next ones.
        let mut pause = SHORT;
        while net.pending.lock().is_some() {
            thread::sleep(pause);
            pause = (pause * 2).min(LONG);
        }
    }
}

impl VirtioDevice for Net {
    const ID: u32 = 1;
    const QUEUES: usize = 2;

    fn features(&self) -> u64 {
        FEATURE_CHECKSUM
            | FEATURE_MTU
            | FEATURE_MAC
            | FEATURE_HOST_TSO4
            | FEATURE_HOST_TSO6
            | FEATURE_HOST_ECN
    }

    fn config(&self) -> Vec<u8> {
        // The status and the number of queue pairs mean nothing without their
        // features.
        let mut config = self.mac.to_vec();
        config.extend_from_slice(&[0; 4]);
        config.extend_from_slice(&MTU.to_le_bytes());
        config
    }

    fn is_ready(&self, queue: usize) -> bool {
        if queue != RECEIVE {
            return true;
        }
        let mut pending = self.pending.lock();
        if pending.is_none() {
            *pending = self.fetch();
        }
        pending.is_some()
    }

    fn handle(&self, queue: usize, request: &mut Chain<'_>) -> Result<(), Broken> {
        if queue == RECEIVE {
            if let Some(frame) = self.pending.lock().take() {
                request.write(&frame)?;
            }
            return Ok(());
        }
        let length = request.readable();
        if !(HEADER..=TRANSMIT_MAX).contains(&length) {
            return Err(Broken);
        }
        let mut frame = alloc::vec![0; length];
        request.read(&mut frame)?;
        // Nobody misses a frame that the host refuses more than any other that
        // gets lost.
        if let Ok(stream) = self.tap.handle().as_stream() {
            let _ = stream.write(&frame);
        }
        Ok(())
    }
}
