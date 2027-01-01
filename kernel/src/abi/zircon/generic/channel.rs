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
    inbox: IrqSpinLock<Inbox>,
}

#[derive(Default)]
struct Inbox {
    messages: VecDeque<Message>,
    /// The calls that wait at this end for their answer.
    calls: Vec<Call>,
    /// How many calls there were.
    count: u32,
}

/// A message that somebody waits for the answer to.
struct Call {
    /// The transaction that its first bytes name, and the answer's.
    transaction: u32,
    /// The task that waits.
    caller: usize,
    answer: Option<Message>,
    answered: Arc<AtomicBool>,
}

impl Channel {
    fn new(peer: Peer) -> Self {
        Self {
            base: Base::new(signal::WRITABLE),
            peer,
            inbox: IrqSpinLock::new(Inbox::default()),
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
        let transaction = message.transaction();
        if let Some(call) = inbox
            .calls
            .iter_mut()
            .find(|call| call.answer.is_none() && Some(call.transaction) == transaction)
        {
            call.answer = Some(message);
            call.answered.store(true, Ordering::Release);
            drop(inbox);
            self.base.signals.waker().wake_all();
            return Ok(());
        }
        if inbox.messages.len() >= MAX_WAITING {
            return Err(Status::ShouldWait);
        }
        inbox.messages.push_back(message);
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
        let Some(next) = inbox.messages.front() else {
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
        let message = inbox.messages.pop_front().ok_or(Status::ShouldWait)?;
        if inbox.messages.is_empty() {
            self.base.signals.update(signal::READABLE, 0);
        }
        drop(inbox);
        if fits {
            Ok(message)
        } else {
            Err(Status::BufferTooSmall)
        }
    }

    /// Send `message` as `caller`'s, with a transaction of its own as its first
    /// bytes. The answer goes to [`Self::answer`].
    pub(super) fn call(&self, caller: usize, mut message: Message) -> Result<()> {
        let mut inbox = self.inbox.lock();
        let transaction = loop {
            inbox.count = inbox.count.wrapping_add(1);
            // Programs' own transactions are the numbers without this bit.
            let transaction = inbox.count | 1 << 31;
            if !inbox
                .calls
                .iter()
                .any(|call| call.transaction == transaction)
            {
                break transaction;
            }
        };
        message
            .bytes
            .get_mut(..4)
            .ok_or(Status::InvalidArgs)?
            .copy_from_slice(&transaction.to_le_bytes());
        inbox.calls.push(Call {
            transaction,
            caller,
            answer: None,
            answered: Arc::new(AtomicBool::new(false)),
        });
        drop(inbox);
        self.write(message).inspect_err(|_| {
            self.answer(caller);
        })
    }

    /// Whether `caller`'s call is answered, if it waits for one here.
    pub(super) fn answered(&self, caller: usize) -> Option<Arc<AtomicBool>> {
        let inbox = self.inbox.lock();
        let mut calls = inbox.calls.iter();
        calls
            .find(|call| call.caller == caller)
            .map(|call| call.answered.clone())
    }

    /// End `caller`'s call.
    pub(super) fn answer(&self, caller: usize) -> Option<Message> {
        let mut inbox = self.inbox.lock();
        let index = inbox.calls.iter().position(|call| call.caller == caller)?;
        inbox.calls.swap_remove(index).answer
    }
}

impl Message {
    /// The transaction that it belongs to, if it can name one.
    fn transaction(&self) -> Option<u32> {
        let bytes = self.bytes.first_chunk()?;
        Some(u32::from_le_bytes(*bytes))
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
        let inbox = core::mem::take(&mut *self.inbox.lock());
        let answers = inbox.calls.into_iter().filter_map(|call| call.answer);
        discard(inbox.messages.into_iter().chain(answers).collect());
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
    fn answers_go_to_their_callers() {
        let (client, server) = Channel::pair();
        assert_eq!(client.call(1, message(b"abc")), Err(Status::InvalidArgs));
        client.call(1, message(b"....one")).unwrap();
        client.call(2, message(b"....two")).unwrap();
        let mut requests: Vec<_> = (0..2)
            .map(|_| server.read(false, |_, _| true).unwrap())
            .collect();
        requests.reverse();
        for request in requests {
            assert_ne!(request.transaction().unwrap() >> 31, 0);
            server.write(request).unwrap();
        }
        server.write(message(b"\0\0\0\0event")).unwrap();
        assert!(client.answered(1).unwrap().load(Ordering::Relaxed));
        assert_eq!(client.answer(1).unwrap().bytes[4..], *b"one");
        assert_eq!(client.answer(2).unwrap().bytes[4..], *b"two");
        assert!(client.answered(1).is_none() && client.answer(1).is_none());
        assert_eq!(
            client.read(false, |_, _| true).unwrap().bytes[4..],
            *b"event"
        );
        // An answer that comes too late is a message like any other.
        client.call(1, message(b"....")).unwrap();
        assert!(client.answer(1).is_none());
        server
            .write(server.read(false, |_, _| true).unwrap())
            .unwrap();
        assert!(client.read(false, |_, _| true).is_ok());
        drop(server);
        assert_eq!(client.call(1, message(b"....")), Err(Status::PeerClosed));
        assert!(client.answered(1).is_none());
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
