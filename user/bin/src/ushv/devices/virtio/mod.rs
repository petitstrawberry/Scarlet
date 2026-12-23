//! VIRTIO devices behind the MMIO transport, as in section 4.2 of the VIRTIO
//! specification 1.2.

pub mod block;
pub mod console;
pub mod net;
mod queue;
pub mod rng;

use alloc::sync::Arc;
use alloc::vec::Vec;
use scarlet_std::println;
use scarlet_std::sync::Mutex;

use crate::device::{IrqLine, MmioDevice};
use crate::memory::GuestMemory;
pub use queue::{Broken, Chain};
use queue::{MAX_SIZE, Queue};

/// What is behind the transport.
pub trait VirtioDevice: Send + Sync {
    /// The device type, as in section 5 of the specification.
    const ID: u32;
    /// The number of queues.
    const QUEUES: usize;

    /// The features besides those of the transport.
    fn features(&self) -> u64 {
        0
    }

    /// The configuration space.
    fn config(&self) -> Vec<u8> {
        Vec::new()
    }

    /// Whether there is something to do for a request in this queue. Otherwise
    /// it stays available until [`VirtioMmio::process`].
    fn is_ready(&self, _queue: usize) -> bool {
        true
    }

    /// Handle a request. An error stops the device.
    fn handle(&self, queue: usize, request: &mut Chain<'_>) -> Result<(), Broken>;
}

const FEATURE_VERSION_1: u64 = 1 << 32;

const STATUS_FEATURES_OK: u32 = 8;
const STATUS_DRIVER_OK: u32 = 4;
const STATUS_NEEDS_RESET: u32 = 64;

const INTERRUPT_USED_BUFFER: u32 = 1;
const INTERRUPT_CONFIGURATION: u32 = 2;

mod register {
    pub const MAGIC: u64 = 0x000;
    pub const VERSION: u64 = 0x004;
    pub const DEVICE_ID: u64 = 0x008;
    pub const VENDOR_ID: u64 = 0x00c;
    pub const DEVICE_FEATURES: u64 = 0x010;
    pub const DEVICE_FEATURES_SELECT: u64 = 0x014;
    pub const DRIVER_FEATURES: u64 = 0x020;
    pub const DRIVER_FEATURES_SELECT: u64 = 0x024;
    pub const QUEUE_SELECT: u64 = 0x030;
    pub const QUEUE_SIZE_MAX: u64 = 0x034;
    pub const QUEUE_SIZE: u64 = 0x038;
    pub const QUEUE_READY: u64 = 0x044;
    pub const QUEUE_NOTIFY: u64 = 0x050;
    pub const INTERRUPT_STATUS: u64 = 0x060;
    pub const INTERRUPT_ACKNOWLEDGE: u64 = 0x064;
    pub const STATUS: u64 = 0x070;
    pub const QUEUE_DESCRIPTORS: u64 = 0x080;
    pub const QUEUE_AVAILABLE: u64 = 0x090;
    pub const QUEUE_USED: u64 = 0x0a0;
    pub const SHARED_MEMORY_LENGTH: u64 = 0x0b0;
    pub const SHARED_MEMORY_BASE_HIGH: u64 = 0x0bc;
    pub const CONFIG: u64 = 0x100;
}

#[derive(Default)]
struct State {
    status: u32,
    interrupts: u32,
    device_features_select: u32,
    driver_features_select: u32,
    driver_features: u64,
    queue_select: usize,
    queues: Vec<Queue>,
}

impl State {
    fn new(queues: usize) -> Self {
        Self {
            queues: alloc::vec![Queue::default(); queues],
            ..Self::default()
        }
    }

    fn is_running(&self) -> bool {
        self.status & (STATUS_DRIVER_OK | STATUS_NEEDS_RESET) == STATUS_DRIVER_OK
    }
}

/// The half of a 64-bit value that a 32-bit register shows.
fn half(value: u64, high: bool) -> u32 {
    (value >> if high { 32 } else { 0 }) as u32
}

fn set_half(value: &mut u64, high: bool, half: u32) {
    let shift = if high { 32 } else { 0 };
    *value = *value & !(0xffff_ffff << shift) | u64::from(half) << shift;
}

pub struct VirtioMmio<D> {
    device: D,
    memory: Arc<GuestMemory>,
    irq: IrqLine,
    state: Mutex<State>,
}

impl<D: VirtioDevice> VirtioMmio<D> {
    pub fn new(device: D, memory: Arc<GuestMemory>, irq: IrqLine) -> Self {
        Self {
            device,
            memory,
            irq,
            state: Mutex::new(State::new(D::QUEUES)),
        }
    }

    pub fn device(&self) -> &D {
        &self.device
    }

    /// Handle the requests in a queue for which the device is ready.
    pub fn process(&self, queue: usize) {
        self.process_locked(&mut self.state.lock(), queue);
    }

    fn process_locked(&self, state: &mut State, index: usize) {
        if !state.is_running() {
            return;
        }
        let Some(queue) = state.queues.get_mut(index) else {
            return;
        };
        match self.handle_requests(index, queue) {
            Ok(false) => return,
            Ok(true) => state.interrupts |= INTERRUPT_USED_BUFFER,
            Err(Broken) => {
                println!("[ushv] virtio device {} got an invalid request", D::ID);
                state.status |= STATUS_NEEDS_RESET;
                state.interrupts |= INTERRUPT_CONFIGURATION;
            }
        }
        self.irq.set(true);
    }

    /// Whether the driver wants an interrupt.
    fn handle_requests(&self, index: usize, queue: &mut Queue) -> Result<bool, Broken> {
        let mut interrupt = false;
        while self.device.is_ready(index)
            && let Some(mut request) = queue.pop(&self.memory)?
        {
            self.device.handle(index, &mut request)?;
            interrupt |= queue.push(request)?;
        }
        Ok(interrupt)
    }

    fn features(&self) -> u64 {
        self.device.features() | FEATURE_VERSION_1
    }

    fn read_register(&self, state: &State, offset: u64) -> u32 {
        const MAGIC: u32 = u32::from_le_bytes(*b"virt");
        const VENDOR: u32 = u32::from_le_bytes(*b"SCRL");
        let queue = state.queues.get(state.queue_select);
        match offset {
            register::MAGIC => MAGIC,
            register::VERSION => 2,
            register::DEVICE_ID => D::ID,
            register::VENDOR_ID => VENDOR,
            register::DEVICE_FEATURES if state.device_features_select < 2 => {
                half(self.features(), state.device_features_select == 1)
            }
            register::QUEUE_SIZE_MAX => queue.map_or(0, |_| MAX_SIZE.into()),
            register::QUEUE_READY => queue.is_some_and(|queue| queue.ready).into(),
            register::INTERRUPT_STATUS => state.interrupts,
            register::STATUS => state.status,
            // There is no shared memory.
            register::SHARED_MEMORY_LENGTH..=register::SHARED_MEMORY_BASE_HIGH => u32::MAX,
            _ => 0,
        }
    }

    fn write_register(&self, state: &mut State, offset: u64, value: u32) {
        let queue_select = state.queue_select;
        // The driver may only set up a queue that is not ready.
        let setup = state
            .queues
            .get_mut(queue_select)
            .filter(|queue| !queue.ready);
        match offset {
            register::DEVICE_FEATURES_SELECT => state.device_features_select = value,
            register::DRIVER_FEATURES_SELECT => state.driver_features_select = value,
            register::DRIVER_FEATURES if state.driver_features_select < 2 => {
                let high = state.driver_features_select == 1;
                set_half(&mut state.driver_features, high, value);
            }
            register::QUEUE_SELECT => state.queue_select = value as usize,
            register::QUEUE_SIZE => {
                if let Some(queue) = setup {
                    queue.size = value as u16;
                }
            }
            register::QUEUE_READY => {
                if value & 1 == 0 {
                    if let Some(queue) = state.queues.get_mut(queue_select) {
                        *queue = Queue::default();
                    }
                } else if let Some(queue) = setup {
                    queue.ready = queue.size.is_power_of_two() && queue.size <= MAX_SIZE;
                }
            }
            register::QUEUE_NOTIFY => self.process_locked(state, value as usize),
            register::INTERRUPT_ACKNOWLEDGE => {
                state.interrupts &= !value;
                self.irq.set(state.interrupts != 0);
            }
            register::STATUS if value == 0 => {
                *state = State::new(D::QUEUES);
                self.irq.set(false);
            }
            register::STATUS => {
                state.status = value | state.status & STATUS_NEEDS_RESET;
                let unknown = state.driver_features & !self.features();
                if unknown != 0 || state.driver_features & FEATURE_VERSION_1 == 0 {
                    state.status &= !STATUS_FEATURES_OK;
                }
                if state.is_running() {
                    for queue in 0..D::QUEUES {
                        self.process_locked(state, queue);
                    }
                }
            }
            register::QUEUE_DESCRIPTORS..=0x0a4 => {
                let Some(queue) = setup else {
                    return;
                };
                let address = match offset & !0x4 {
                    register::QUEUE_DESCRIPTORS => &mut queue.descriptors,
                    register::QUEUE_AVAILABLE => &mut queue.available,
                    register::QUEUE_USED => &mut queue.used,
                    _ => return,
                };
                set_half(address, offset & 0x4 != 0, value);
            }
            _ => {}
        }
    }
}

impl<D: VirtioDevice> MmioDevice for VirtioMmio<D> {
    fn read(&self, offset: u64, size: u8) -> u64 {
        if let Some(offset) = offset.checked_sub(register::CONFIG) {
            let config = self.device.config();
            let bytes = config.iter().skip(offset as usize).take(size.into());
            return bytes
                .rev()
                .fold(0, |value, byte| value << 8 | u64::from(*byte));
        }
        if size != 4 {
            return 0;
        }
        self.read_register(&self.state.lock(), offset).into()
    }

    fn write(&self, offset: u64, size: u8, data: u64) {
        if offset < register::CONFIG && size == 4 {
            self.write_register(&mut self.state.lock(), offset, data as u32);
        }
    }
}
