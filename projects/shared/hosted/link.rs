//! A lossless byte stream between the host process and its guest.
//!
//! The guest sees a character device; the host holds a [`Link`] with blocking
//! `read` and `write_all`. Unlike the console, nothing is ever dropped: a full
//! queue makes the writer wait (the host) or report that it would block (the
//! guest, which polls for room). Both directions live in this process, so no
//! host descriptor or network carries the bytes.

use scarlet::{
    arch::Trapframe,
    device::{Device, DeviceCapability, DeviceType, char::CharDevice, manager::DeviceManager},
    interrupt::{
        CpuId, InterruptClaim, InterruptId, InterruptManager, InterruptResult, InterruptSource,
    },
    object::capability::{
        ControlOps, MemoryMappingInfo, MemoryMappingOps, ReadyInterest, ReadySet,
        SelectWaitOutcome, Selectable, StreamError,
    },
    sync::{
        ReadinessRegistration,
        waker::{WaitResult, Waker},
    },
    task::mytask,
    timer::get_time_ns,
};
use std::{
    any::Any,
    collections::VecDeque,
    io,
    sync::{Arc, Condvar, Mutex, Weak, mpsc},
    thread,
};

/// Bytes each direction holds before its writer waits.
const CAPACITY: usize = 256 * 1024;

#[derive(Default)]
struct Queues {
    to_guest: VecDeque<u8>,
    to_host: VecDeque<u8>,
    /// The host side is gone: the guest reads end of stream.
    host_closed: bool,
    /// The guest closed the device: the host reads end of stream.
    guest_closed: bool,
}

struct Shared {
    queues: Mutex<Queues>,
    /// Signalled when the guest adds bytes for the host or takes bytes from it.
    host_wake: Condvar,
    /// Wakes guest pollers through this device's interrupt.
    raise: mpsc::SyncSender<()>,
}

impl Shared {
    fn wake_guest(&self) {
        // A full channel already holds a pending interrupt.
        let _ = self.raise.try_send(());
    }
}

/// The host's end of a link.
pub struct Link {
    shared: Arc<Shared>,
}

impl Link {
    /// Read what the guest wrote, waiting for at least one byte. Returns 0
    /// once the guest has closed the device and everything is read.
    pub fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut queues = self.shared.queues.lock().unwrap();
        loop {
            if !queues.to_host.is_empty() {
                let count = buffer.len().min(queues.to_host.len());
                for (destination, byte) in buffer.iter_mut().zip(queues.to_host.drain(..count)) {
                    *destination = byte;
                }
                drop(queues);
                // The guest may be waiting for room.
                self.shared.wake_guest();
                return Ok(count);
            }
            if queues.guest_closed || queues.host_closed {
                return Ok(0);
            }
            queues = self.shared.host_wake.wait(queues).unwrap();
        }
    }

    /// Hand all of `bytes` to the guest, waiting while its queue is full.
    pub fn write_all(&self, mut bytes: &[u8]) -> io::Result<()> {
        let mut queues = self.shared.queues.lock().unwrap();
        while !bytes.is_empty() {
            if queues.host_closed || queues.guest_closed {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let room = CAPACITY - queues.to_guest.len();
            if room == 0 {
                queues = self.shared.host_wake.wait(queues).unwrap();
                continue;
            }
            let count = room.min(bytes.len());
            queues.to_guest.extend(&bytes[..count]);
            bytes = &bytes[count..];
            self.shared.wake_guest();
        }
        Ok(())
    }

    /// Close the host's side: the guest reads end of stream after the
    /// bytes already queued.
    pub fn close(&self) {
        self.shared.queues.lock().unwrap().host_closed = true;
        self.shared.host_wake.notify_all();
        self.shared.wake_guest();
    }

    /// A second handle on the same host end, for a reader and a writer on
    /// different threads.
    pub fn handle(&self) -> Self {
        Self {
            shared: self.shared.clone(),
        }
    }
}

/// Register a link device named `name` whose interrupt `irq` belongs to the
/// vCPU `cpu`, and return the host's end.
pub fn attach(name: &'static str, cpu: CpuId, irq: InterruptId) -> io::Result<Link> {
    let (raise, pending) = mpsc::sync_channel(1);
    // A host thread may not take a vCPU's interrupt locks itself.
    thread::Builder::new()
        .name(format!("scarlet-{name}-irq"))
        .spawn(move || {
            while pending.recv().is_ok() {
                if scarlet::hosted::raise_external_interrupt(cpu, irq).is_err() {
                    break;
                }
            }
        })?;
    let shared = Arc::new(Shared {
        queues: Mutex::new(Queues::default()),
        host_wake: Condvar::new(),
        raise,
    });
    let device = Arc::new(LinkDevice {
        name,
        shared: shared.clone(),
        readiness: Arc::new(Waker::new_interruptible("host-link")),
        irq,
    });
    let source: Arc<dyn InterruptSource> = Arc::new(LinkIrq(Arc::downgrade(&device)));
    let interrupts = InterruptManager::global();
    interrupts
        .register_interrupt_source(irq, source)
        .and_then(|()| interrupts.enable_external_interrupt(irq, cpu))
        .map_err(|error| io::Error::other(format!("Cannot register link IRQ: {error}")))?;
    DeviceManager::get_manager().register_device_with_name(name.into(), device);
    Ok(Link { shared })
}

struct LinkDevice {
    name: &'static str,
    shared: Arc<Shared>,
    readiness: Arc<Waker>,
    irq: InterruptId,
}

impl LinkDevice {
    fn hung_up(&self) -> bool {
        self.shared.queues.lock().unwrap().host_closed
    }

    /// Put the calling task to sleep until `ready`, woken by this device's
    /// interrupt; a signal ends the wait.
    fn wait(&self, ready: impl FnMut() -> bool) -> Result<(), StreamError> {
        let task = mytask().ok_or(StreamError::WouldBlock)?;
        match self.readiness.wait_with_condition(
            task.get_id(),
            task.get_trapframe(),
            None,
            0,
            ready,
        ) {
            WaitResult::Interrupted => Err(StreamError::Interrupted),
            _ => Ok(()),
        }
    }

    /// Queue as much as fits now; 0 when nothing does.
    fn queue(&self, bytes: &[u8]) -> Result<usize, &'static str> {
        let count = {
            let mut queues = self.shared.queues.lock().unwrap();
            if queues.host_closed {
                return Err("Host link closed");
            }
            let count = (CAPACITY - queues.to_host.len()).min(bytes.len());
            queues.to_host.extend(&bytes[..count]);
            count
        };
        if count != 0 {
            self.shared.host_wake.notify_all();
        }
        Ok(count)
    }
}

struct LinkIrq(Weak<LinkDevice>);

impl InterruptSource for LinkIrq {
    fn interrupt_id(&self) -> Option<InterruptId> {
        self.0.upgrade().map(|device| device.irq)
    }

    fn claim_interrupt(&self) -> InterruptResult<InterruptClaim> {
        let Some(device) = self.0.upgrade() else {
            return Ok(InterruptClaim::NotMine);
        };
        device.readiness.wake_all();
        Ok(InterruptClaim::Handled)
    }
}

impl Device for LinkDevice {
    fn name(&self) -> &'static str {
        self.name
    }

    fn device_type(&self) -> DeviceType {
        DeviceType::Char
    }

    // Not a serial port: no terminal is made of it.
    fn capabilities(&self) -> &'static [DeviceCapability] {
        &[]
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

impl CharDevice for LinkDevice {
    fn read_byte(&self) -> Option<u8> {
        let mut byte = [0];
        (self.read(&mut byte) == 1).then_some(byte[0])
    }

    fn write_byte(&self, byte: u8) -> Result<(), &'static str> {
        match self.write(&[byte])? {
            1 => Ok(()),
            _ => Err("Host link is full"),
        }
    }

    fn read(&self, buffer: &mut [u8]) -> usize {
        let count = {
            let mut queues = self.shared.queues.lock().unwrap();
            let count = buffer.len().min(queues.to_guest.len());
            for (destination, byte) in buffer.iter_mut().zip(queues.to_guest.drain(..count)) {
                *destination = byte;
            }
            count
        };
        if count != 0 {
            // The host may be waiting for room.
            self.shared.host_wake.notify_all();
        }
        count
    }

    /// Queue the bytes, waiting while the host's queue is full.
    fn write(&self, bytes: &[u8]) -> Result<usize, &'static str> {
        if bytes.is_empty() {
            return Ok(0);
        }
        loop {
            let count = self.queue(bytes)?;
            if count != 0 {
                return Ok(count);
            }
            self.wait(|| self.can_write() || self.hung_up())
                .map_err(|_| "Interrupted")?;
        }
    }

    /// Wait for bytes, as a pipe does; end of stream once the host closed.
    fn try_read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        loop {
            let count = self.read(buffer);
            if count != 0 || buffer.is_empty() || self.hung_up() {
                return Ok(count);
            }
            self.wait(|| self.can_read() || self.hung_up())?;
        }
    }

    fn try_read_at(&self, _: u64, buffer: &mut [u8]) -> Result<usize, StreamError> {
        self.try_read(buffer)
    }

    fn can_read(&self) -> bool {
        !self.shared.queues.lock().unwrap().to_guest.is_empty()
    }

    fn can_write(&self) -> bool {
        let queues = self.shared.queues.lock().unwrap();
        !queues.host_closed && queues.to_host.len() < CAPACITY
    }
}

impl ControlOps for LinkDevice {}

impl MemoryMappingOps for LinkDevice {
    fn get_mapping_info(&self, _: usize, _: usize) -> Result<MemoryMappingInfo, &'static str> {
        Err("Host link is a byte stream")
    }

    fn supports_mmap(&self) -> bool {
        false
    }
}

impl Selectable for LinkDevice {
    fn is_hung_up(&self) -> bool {
        self.hung_up()
    }

    fn current_ready(&self, interest: ReadyInterest) -> ReadySet {
        let closed = self.hung_up();
        ReadySet {
            read: interest.read && (closed || self.can_read()),
            write: interest.write && self.can_write(),
            except: interest.except && closed,
        }
    }

    fn subscribe_readiness(
        &self,
        _: ReadyInterest,
        waiter: &Arc<Waker>,
    ) -> Option<Vec<ReadinessRegistration>> {
        Some(vec![self.readiness.subscribe_readiness(waiter)])
    }

    fn wait_until_ready(
        &self,
        interest: ReadyInterest,
        trapframe: &mut Trapframe,
        timeout_ns: Option<u64>,
        _min_wait_ns: u64,
    ) -> SelectWaitOutcome {
        let ready = || {
            let set = self.current_ready(interest);
            set.read || set.write || set.except
        };
        let Some(task) = mytask() else {
            return SelectWaitOutcome::TimedOut;
        };
        let deadline = timeout_ns.map(|ns| get_time_ns().saturating_add(ns));
        loop {
            if ready() {
                return SelectWaitOutcome::Ready;
            }
            let result = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_sub(get_time_ns());
                    if remaining == 0 {
                        return SelectWaitOutcome::TimedOut;
                    }
                    self.readiness.clone().wait_with_timeout_result_until_owned(
                        task.get_id(),
                        trapframe,
                        remaining,
                        ready,
                    )
                }
                None => {
                    self.readiness
                        .clone()
                        .wait_result_until_owned(task.get_id(), trapframe, ready)
                }
            };
            match result {
                WaitResult::Interrupted => return SelectWaitOutcome::Interrupted,
                WaitResult::TimedOut if !ready() => return SelectWaitOutcome::TimedOut,
                _ => {}
            }
        }
    }
}
