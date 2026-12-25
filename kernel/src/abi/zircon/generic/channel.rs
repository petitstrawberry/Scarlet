//! Channels: two ends that send each other messages of bytes and handles.

use super::{
    object::{Base, Handle, signal},
    status::{Result, Status},
};
use crate::sync::IrqSpinLock;
use alloc::{
    collections::VecDeque,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, Ordering};

/// `ZX_CHANNEL_MAX_MSG_BYTES`
pub(super) const MAX_BYTES: usize = 65536;
/// `ZX_CHANNEL_MAX_MSG_HANDLES`
pub(super) const MAX_HANDLES: usize = 64;
/// Messages that wait at one end before the kernel refuses more. Zircon stops
/// a process that gets near such a number.
const MAX_WAITING: usize = 4096;

pub(super) struct Message {
    pub bytes: Vec<u8>,
    pub handles: Vec<Handle>,
}

/// What is at the other end.
enum Peer {
    Channel(Weak<Channel>),
    /// The kernel, which answers each message at once.
    Service(fn(&Message) -> Option<Message>),
}

/// One end of a channel.
pub(super) struct Channel {
    pub base: Base,
    peer: Peer,
    inbox: IrqSpinLock<VecDeque<Message>>,
}

impl Channel {
    fn new(peer: Peer) -> Self {
        Self {
            base: Base::new(signal::WRITABLE),
            peer,
            inbox: IrqSpinLock::new(VecDeque::new()),
        }
    }

    /// Both ends of a new channel.
    pub(super) fn pair() -> (Arc<Self>, Arc<Self>) {
        let mut other = None;
        let first = Arc::new_cyclic(|first| {
            let second = Arc::new(Self::new(Peer::Channel(first.clone())));
            let end = Self::new(Peer::Channel(Arc::downgrade(&second)));
            other = Some(second);
            end
        });
        (first, other.expect("made above"))
    }

    /// An end of a channel whose other end is `service`.
    pub(super) fn to_service(service: fn(&Message) -> Option<Message>) -> Arc<Self> {
        Arc::new(Self::new(Peer::Service(service)))
    }

    /// The other end, if that is an object and still there.
    pub(super) fn peer(&self) -> Option<Arc<Self>> {
        match &self.peer {
            Peer::Channel(peer) => peer.upgrade(),
            Peer::Service(_) => None,
        }
    }

    /// The identity of the object at the other end.
    pub(super) fn peer_koid(&self) -> u64 {
        self.peer().map_or(0, |peer| peer.base.koid)
    }

    /// Put `message` where this end reads it.
    pub(super) fn deliver(&self, message: Message) -> Result<()> {
        let mut inbox = self.inbox.lock();
        if inbox.len() >= MAX_WAITING {
            return Err(Status::ShouldWait);
        }
        inbox.push_back(message);
        self.base.signals.update(0, signal::READABLE);
        Ok(())
    }

    /// Send `message` to the other end.
    pub(super) fn write(&self, message: Message) -> Result<()> {
        match &self.peer {
            Peer::Channel(peer) => peer.upgrade().ok_or(Status::PeerClosed)?.deliver(message),
            Peer::Service(service) => match service(&message) {
                Some(answer) => self.deliver(answer),
                None => Ok(()),
            },
        }
    }

    /// Take the next message if `fits` accepts its numbers of bytes and
    /// handles. Otherwise leave it, or drop it if `discard`.
    pub(super) fn read(
        &self,
        discard: bool,
        fits: impl FnOnce(usize, usize) -> bool,
    ) -> Result<Message> {
        let mut inbox = self.inbox.lock();
        let Some(next) = inbox.front() else {
            let open = match &self.peer {
                Peer::Channel(peer) => peer.strong_count() != 0,
                Peer::Service(_) => true,
            };
            return Err(if open {
                Status::ShouldWait
            } else {
                Status::PeerClosed
            });
        };
        let fits = fits(next.bytes.len(), next.handles.len());
        if !fits && !discard {
            return Err(Status::BufferTooSmall);
        }
        let message = inbox.pop_front().ok_or(Status::ShouldWait)?;
        if inbox.is_empty() {
            self.base.signals.update(signal::READABLE, 0);
        }
        drop(inbox);
        if fits {
            Ok(message)
        } else {
            Err(Status::BufferTooSmall)
        }
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        if let Peer::Channel(peer) = &self.peer
            && let Some(peer) = peer.upgrade()
        {
            peer.base
                .signals
                .update(signal::WRITABLE, signal::PEER_CLOSED);
        }
        discard(core::mem::take(&mut *self.inbox.lock()));
    }
}

/// Drop messages that nobody reads. They can hold channels with such messages
/// themselves, to any depth, so they are dropped one after another and not one
/// inside the other.
fn discard(messages: VecDeque<Message>) {
    static WAITING: IrqSpinLock<VecDeque<Message>> = IrqSpinLock::new(VecDeque::new());
    static DROPPING: AtomicBool = AtomicBool::new(false);
    if messages.is_empty() {
        return;
    }
    WAITING.lock().extend(messages);
    // Whoever is dropping messages already takes these too, if it does not
    // stop at this moment.
    while !WAITING.lock().is_empty() && !DROPPING.swap(true, Ordering::AcqRel) {
        loop {
            let message = WAITING.lock().pop_front();
            if message.is_none() {
                break;
            }
        }
        DROPPING.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::object::{Object, rights},
        *,
    };

    fn message(bytes: &[u8]) -> Message {
        Message {
            bytes: bytes.to_vec(),
            handles: Vec::new(),
        }
    }

    #[test_case]
    fn channels_in_channels_do_not_use_up_the_stack() {
        let (outermost, mut end) = Channel::pair();
        for _ in 0..20_000 {
            let (next, other) = Channel::pair();
            let handle = Handle::new(Object::Channel(end), rights::CHANNEL);
            next.write(Message {
                bytes: Vec::new(),
                handles: alloc::vec![handle],
            })
            .unwrap();
            end = other;
        }
        drop(end);
        assert_eq!(
            outermost.base.signals.get() & signal::PEER_CLOSED,
            signal::PEER_CLOSED
        );
    }

    #[test_case]
    fn messages_arrive_in_order_and_signals_follow() {
        let (first, second) = Channel::pair();
        assert_eq!(first.peer_koid(), second.base.koid);
        assert_eq!(second.base.signals.get(), signal::WRITABLE);
        first.write(message(b"one")).unwrap();
        first.write(message(b"two")).unwrap();
        assert_eq!(
            second.base.signals.get(),
            signal::WRITABLE | signal::READABLE
        );
        assert_eq!(
            second.read(false, |bytes, _| bytes < 3).err(),
            Some(Status::BufferTooSmall)
        );
        assert_eq!(second.read(false, |_, _| true).unwrap().bytes, b"one");
        drop(first);
        assert_eq!(
            second.base.signals.get(),
            signal::READABLE | signal::PEER_CLOSED
        );
        assert_eq!(second.write(message(b"x")), Err(Status::PeerClosed));
        assert_eq!(
            second.read(true, |_, _| false).err(),
            Some(Status::BufferTooSmall)
        );
        assert_eq!(
            second.read(false, |_, _| true).err(),
            Some(Status::PeerClosed)
        );
        assert_eq!(second.base.signals.get(), signal::PEER_CLOSED);
    }
}
