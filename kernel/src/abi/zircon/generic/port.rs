//! Ports: queues of packets, which programs put there and which say that an
//! object asserts a signal.

use super::{
    object::Base,
    status::{Result, Status},
};
use crate::sync::{IrqSpinLock, Waker};
use alloc::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, Ordering};

/// `zx_port_packet_t`: a key, a type, a status and 32 bytes that depend on the
/// type.
pub(super) type Packet = [u8; 48];

/// `ZX_PKT_TYPE_USER`
pub(super) const USER: u32 = 0;
/// `ZX_PKT_TYPE_SIGNAL_ONE`
const SIGNAL_ONE: u32 = 1;

/// Packets that programs can leave in a port before it refuses more.
const MAX_WAITING: usize = 2048;

/// One `zx_object_wait_async`, which the object and the port share. It ends
/// with its packet.
pub(super) struct Observer {
    pub port: Weak<Port>,
    pub key: u64,
    pub wanted: u32,
    /// Whether the signals have to be asserted anew.
    pub edge: bool,
    /// Whether the packet says when.
    pub timestamp: bool,
    /// The table and the value of the handle that it was made with.
    pub handle: (u64, u32),
    pub over: AtomicBool,
}

impl Observer {
    pub(super) fn is_over(&self) -> bool {
        self.over.load(Ordering::Acquire) || self.port.strong_count() == 0
    }

    /// Send the packet, now that the object asserts `observed`.
    pub(super) fn fire(&self, observed: u32) {
        let Some(port) = self.port.upgrade() else {
            return;
        };
        let time = if self.timestamp {
            crate::timer::get_time_ns()
        } else {
            0
        };
        let mut packet = [0; 48];
        packet[..8].copy_from_slice(&self.key.to_le_bytes());
        packet[8..12].copy_from_slice(&SIGNAL_ONE.to_le_bytes());
        packet[16..20].copy_from_slice(&self.wanted.to_le_bytes());
        packet[20..24].copy_from_slice(&observed.to_le_bytes());
        // How often a read or a write would succeed; at least once.
        packet[24..32].copy_from_slice(&1u64.to_le_bytes());
        packet[32..40].copy_from_slice(&time.to_le_bytes());
        let mut state = port.state.lock();
        if self.over.swap(true, Ordering::AcqRel) {
            return;
        }
        state.tidy(self.key);
        state.packets.push_back((packet, false));
        port.pending.store(true, Ordering::Release);
        drop(state);
        port.waker.wake_all();
    }

    /// End without a packet.
    pub(super) fn cancel(&self) {
        self.over.store(true, Ordering::Release);
        if let Some(port) = self.port.upgrade() {
            port.state.lock().tidy(self.key);
        }
    }
}

#[derive(Default)]
struct State {
    /// The packets, and which of them come from programs.
    packets: VecDeque<(Packet, bool)>,
    from_programs: usize,
    observers: BTreeMap<u64, Vec<Weak<Observer>>>,
}

impl State {
    /// Forget observers for `key` that are over.
    fn tidy(&mut self, key: u64) {
        if let Some(observers) = self.observers.get_mut(&key) {
            observers.retain(|observer| {
                observer
                    .upgrade()
                    .is_some_and(|observer| !observer.over.load(Ordering::Acquire))
            });
            if observers.is_empty() {
                self.observers.remove(&key);
            }
        }
    }
}

pub(super) struct Port {
    pub base: Base,
    pub waker: Arc<Waker>,
    /// Whether there are packets, for those who must not take the lock.
    pending: AtomicBool,
    state: IrqSpinLock<State>,
}

impl Port {
    pub(super) fn new() -> Self {
        Self {
            base: Base::new(0),
            waker: Arc::new(Waker::new_interruptible("zircon_port")),
            pending: AtomicBool::new(false),
            state: IrqSpinLock::new(State::default()),
        }
    }

    pub(super) fn is_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    /// Queue a program's packet.
    pub(super) fn queue(&self, packet: Packet) -> Result<()> {
        let mut state = self.state.lock();
        if state.from_programs == MAX_WAITING {
            return Err(Status::ShouldWait);
        }
        state.from_programs += 1;
        state.packets.push_back((packet, true));
        self.pending.store(true, Ordering::Release);
        drop(state);
        self.waker.wake_all();
        Ok(())
    }

    /// Take the oldest packet.
    pub(super) fn take(&self) -> Option<Packet> {
        let mut state = self.state.lock();
        let (packet, from_program) = state.packets.pop_front()?;
        state.from_programs -= usize::from(from_program);
        self.pending
            .store(!state.packets.is_empty(), Ordering::Release);
        Some(packet)
    }

    /// Let `observer` be cancelled by its key. Comes before the object knows it.
    pub(super) fn expect(&self, observer: &Arc<Observer>) {
        let mut state = self.state.lock();
        let observers = state.observers.entry(observer.key).or_default();
        observers.push(Arc::downgrade(observer));
    }

    /// End the observers for `key` and take their packets back.
    pub(super) fn cancel(&self, key: u64) -> Result<()> {
        let mut state = self.state.lock();
        let mut found = false;
        for observer in state.observers.remove(&key).into_iter().flatten() {
            if let Some(observer) = observer.upgrade() {
                found |= !observer.over.swap(true, Ordering::AcqRel);
            }
        }
        let before = state.packets.len();
        state
            .packets
            .retain(|(packet, from_program)| *from_program || packet[..8] != key.to_le_bytes());
        found |= state.packets.len() != before;
        self.pending
            .store(!state.packets.is_empty(), Ordering::Release);
        if found { Ok(()) } else { Err(Status::NotFound) }
    }
}

#[cfg(test)]
mod tests {
    use super::{super::object::signal, *};

    fn observer(port: &Arc<Port>, key: u64, edge: bool) -> Arc<Observer> {
        let observer = Arc::new(Observer {
            port: Arc::downgrade(port),
            key,
            wanted: signal::READABLE,
            edge,
            timestamp: false,
            handle: (1, key as u32),
            over: AtomicBool::new(false),
        });
        port.expect(&observer);
        observer
    }

    fn keys(port: &Port) -> Vec<u8> {
        core::iter::from_fn(|| port.take())
            .map(|packet| packet[0])
            .collect()
    }

    #[test_case]
    fn an_observer_sends_one_packet() {
        let (port, base) = (Arc::new(Port::new()), Base::new(signal::READABLE));
        base.signals.observe(observer(&port, 1, false));
        base.signals.observe(observer(&port, 2, true));
        assert_eq!(keys(&port), [1]);
        base.signals.update(0, signal::READABLE);
        assert_eq!(keys(&port), []);
        base.signals.update(signal::READABLE, 0);
        base.signals.update(0, signal::READABLE);
        base.signals.update(signal::READABLE, signal::READABLE);
        assert_eq!(keys(&port), [2]);
        assert!(!port.is_pending() && port.state.lock().observers.is_empty());
    }

    #[test_case]
    fn observers_end_with_their_handle_or_by_their_key() {
        let (port, base) = (Arc::new(Port::new()), Base::new(0));
        for key in [1, 2, 3, 3] {
            base.signals.observe(observer(&port, key, false));
        }
        base.signals.forget((1, 1));
        assert_eq!(port.cancel(1), Err(Status::NotFound));
        assert_eq!(port.cancel(3), Ok(()));
        base.signals.update(0, signal::READABLE);
        // A packet that is already there goes too, but not a program's.
        port.queue([2; 48]).unwrap();
        let mut packet = [0; 48];
        packet[0] = 2;
        port.queue(packet).unwrap();
        assert_eq!(port.cancel(2), Ok(()));
        assert_eq!(port.cancel(2), Err(Status::NotFound));
        assert_eq!(keys(&port), [2, 2]);
    }

    #[test_case]
    fn programs_cannot_fill_a_port_without_end() {
        let port = Port::new();
        for _ in 0..MAX_WAITING {
            port.queue([0; 48]).unwrap();
        }
        assert_eq!(port.queue([0; 48]), Err(Status::ShouldWait));
        port.take().unwrap();
        assert_eq!(port.queue([0; 48]), Ok(()));
    }
}
