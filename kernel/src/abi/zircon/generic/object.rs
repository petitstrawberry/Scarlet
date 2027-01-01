//! What every kernel object has, and the handles that refer to objects.
//!
//! The objects are private to this ABI. Nothing in them depends on how a system
//! call arrives, so that they can become neutral kernel objects later.

use super::{
    channel::Channel,
    event::{Event, EventPair},
    port::{Observer, Port},
    process::{Job, Process, Thread},
    status::{Result, Status},
    stream::{DebugLog, Stream},
    timer::Timer,
    vmar::Vmar,
    vmo::Vmo,
};
use crate::sync::{IrqSpinLock, Waker};
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// `zx_rights_t` bits.
pub(super) mod rights {
    pub const DUPLICATE: u32 = 1 << 0;
    pub const TRANSFER: u32 = 1 << 1;
    pub const READ: u32 = 1 << 2;
    pub const WRITE: u32 = 1 << 3;
    pub const EXECUTE: u32 = 1 << 4;
    pub const MAP: u32 = 1 << 5;
    pub const GET_PROPERTY: u32 = 1 << 6;
    pub const SET_PROPERTY: u32 = 1 << 7;
    pub const ENUMERATE: u32 = 1 << 8;
    pub const DESTROY: u32 = 1 << 9;
    pub const SET_POLICY: u32 = 1 << 10;
    pub const GET_POLICY: u32 = 1 << 11;
    pub const SIGNAL: u32 = 1 << 12;
    pub const SIGNAL_PEER: u32 = 1 << 13;
    pub const WAIT: u32 = 1 << 14;
    pub const INSPECT: u32 = 1 << 15;
    pub const MANAGE_JOB: u32 = 1 << 16;
    pub const MANAGE_PROCESS: u32 = 1 << 17;
    pub const MANAGE_THREAD: u32 = 1 << 18;
    pub const MANAGE_SOCKET: u32 = 1 << 20;
    pub const OP_CHILDREN: u32 = 1 << 21;
    pub const RESIZE: u32 = 1 << 22;
    pub const SAME_RIGHTS: u32 = 1 << 31;

    pub const BASIC: u32 = TRANSFER | DUPLICATE | WAIT | INSPECT;
    pub const IO: u32 = READ | WRITE;
    pub const PROPERTY: u32 = GET_PROPERTY | SET_PROPERTY;

    pub const CHANNEL: u32 = TRANSFER | WAIT | INSPECT | IO | SIGNAL | SIGNAL_PEER;
    pub const EVENT: u32 = BASIC | SIGNAL;
    pub const EVENT_PAIR: u32 = EVENT | SIGNAL_PEER;
    pub const JOB: u32 = BASIC
        | IO
        | PROPERTY
        | GET_POLICY
        | SET_POLICY
        | ENUMERATE
        | DESTROY
        | SIGNAL
        | MANAGE_JOB
        | MANAGE_PROCESS
        | MANAGE_THREAD;
    pub const LOG: u32 = BASIC | WRITE | SIGNAL;
    pub const PORT: u32 = BASIC & !WAIT | IO;
    pub const PROCESS: u32 =
        BASIC | IO | PROPERTY | ENUMERATE | DESTROY | SIGNAL | MANAGE_PROCESS | MANAGE_THREAD;
    pub const SOCKET: u32 = BASIC | IO | PROPERTY | SIGNAL | SIGNAL_PEER | MANAGE_SOCKET;
    pub const THREAD: u32 = BASIC | IO | PROPERTY | DESTROY | SIGNAL | MANAGE_THREAD;
    pub const TIMER: u32 = BASIC | WRITE | SIGNAL;
    pub const VMAR: u32 = TRANSFER | DUPLICATE | INSPECT | OP_CHILDREN;
    pub const VMO: u32 = BASIC | IO | PROPERTY | MAP | SIGNAL;
}

/// `zx_signals_t` bits. An object's type gives most of them their meaning.
pub(super) mod signal {
    pub const READABLE: u32 = 1 << 0;
    pub const WRITABLE: u32 = 1 << 1;
    pub const PEER_CLOSED: u32 = 1 << 2;
    /// An event's or a timer's own signal.
    pub const SIGNALED: u32 = 1 << 3;
    /// A task's.
    pub const TERMINATED: u32 = 1 << 3;
    pub const THREAD_RUNNING: u32 = 1 << 4;
    /// Those that no object gives a meaning (`ZX_USER_SIGNAL_ALL`).
    pub const USER: u32 = 0xff00_0000;
}

/// The signals an object asserts, and who waits for them.
pub(super) struct Signals {
    asserted: AtomicU32,
    waker: Arc<Waker>,
    /// Those that a port hears of. The lock also orders the changes.
    observers: IrqSpinLock<Vec<Arc<Observer>>>,
}

impl Signals {
    pub(super) fn get(&self) -> u32 {
        self.asserted.load(Ordering::Acquire)
    }

    /// Take `clear` back, then assert `set`.
    pub(super) fn update(&self, clear: u32, set: u32) {
        let mut observers = self.observers.lock();
        let old = self.asserted.load(Ordering::Acquire);
        let new = old & !clear | set;
        self.asserted.store(new, Ordering::Release);
        if set == 0 {
            return;
        }
        observers.retain(|observer| {
            let before = if observer.edge { old } else { 0 };
            let due = new & !before & observer.wanted != 0;
            if due {
                observer.fire(new);
            }
            !due && !observer.is_over()
        });
        drop(observers);
        self.waker.wake_all();
    }

    /// Let `observer` know once it is due, which can be now.
    pub(super) fn observe(&self, observer: Arc<Observer>) {
        let mut observers = self.observers.lock();
        let asserted = self.get();
        if !observer.edge && asserted & observer.wanted != 0 {
            observer.fire(asserted);
            return;
        }
        observers.retain(|observer| !observer.is_over());
        observers.push(observer);
    }

    /// End what observes through `handle`, a table and a value in it.
    pub(super) fn forget(&self, handle: (u64, u32)) {
        self.observers.lock().retain(|observer| {
            let ends = observer.handle == handle;
            if ends {
                observer.cancel();
            }
            !ends
        });
    }

    pub(super) fn waker(&self) -> Arc<Waker> {
        self.waker.clone()
    }
}

/// A number that nothing had before.
fn next_koid() -> u64 {
    // Smaller ones are reserved (`ZX_KOID_FIRST`).
    static NEXT: AtomicU64 = AtomicU64::new(1024);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The part all objects share.
pub(super) struct Base {
    /// The object's identity; no other object ever has the same.
    pub koid: u64,
    pub signals: Arc<Signals>,
    name: IrqSpinLock<[u8; Base::NAME]>,
}

impl Base {
    /// `ZX_MAX_NAME_LEN`, with the terminating zero.
    pub(super) const NAME: usize = 32;

    pub(super) fn new(signals: u32) -> Self {
        Self {
            koid: next_koid(),
            signals: Arc::new(Signals {
                asserted: AtomicU32::new(signals),
                waker: Arc::new(Waker::new_interruptible("zircon_object")),
                observers: IrqSpinLock::new(Vec::new()),
            }),
            name: IrqSpinLock::new([0; Self::NAME]),
        }
    }

    pub(super) fn named(signals: u32, name: &str) -> Self {
        let base = Self::new(signals);
        base.set_name(name.as_bytes());
        base
    }

    pub(super) fn name(&self) -> [u8; Self::NAME] {
        *self.name.lock()
    }

    /// Set the name to `name`, cut to its first zero and to what fits.
    pub(super) fn set_name(&self, name: &[u8]) {
        let end = name.iter().position(|&byte| byte == 0);
        let length = end.unwrap_or(name.len()).min(Self::NAME - 1);
        let mut value = [0; Self::NAME];
        value[..length].copy_from_slice(&name[..length]);
        *self.name.lock() = value;
    }
}

macro_rules! objects {
    ($($kind:ident = $number:literal,)*) => {
        /// A reference to an object of any type.
        #[derive(Clone)]
        pub(super) enum Object {
            $($kind(Arc<$kind>),)*
        }

        impl Object {
            /// `zx_obj_type_t`
            pub(super) fn kind(&self) -> u32 {
                match self {
                    $(Self::$kind(_) => $number,)*
                }
            }

            pub(super) fn base(&self) -> &Base {
                match self {
                    $(Self::$kind(object) => &object.base,)*
                }
            }
        }

        $(impl TryFrom<Object> for Arc<$kind> {
            type Error = Status;

            fn try_from(object: Object) -> Result<Self> {
                match object {
                    Object::$kind(object) => Ok(object),
                    #[allow(unreachable_patterns)]
                    _ => Err(Status::WrongType),
                }
            }
        })*
    };
}

objects! {
    Process = 1,
    Thread = 2,
    Vmo = 3,
    Channel = 4,
    Event = 5,
    Port = 6,
    DebugLog = 12,
    Stream = 14,
    EventPair = 16,
    Job = 17,
    Vmar = 18,
    Timer = 22,
}

impl Object {
    /// The koid of the object this one is tied to: its other end.
    pub(super) fn related_koid(&self) -> u64 {
        match self {
            Self::Channel(channel) => channel.peer_koid(),
            Self::EventPair(event) => event.peer().map_or(0, |peer| peer.base.koid),
            _ => 0,
        }
    }
}

/// An object and what its holder may do with it.
#[derive(Clone)]
pub(super) struct Handle {
    pub object: Object,
    pub rights: u32,
}

impl Handle {
    pub(super) fn new(object: Object, rights: u32) -> Self {
        Self { object, rights }
    }

    /// The same handle with `rights`, which must not add any.
    pub(super) fn restrict(mut self, rights: u32) -> Result<Self> {
        if rights != rights::SAME_RIGHTS {
            if rights & !self.rights != 0 {
                return Err(Status::InvalidArgs);
            }
            self.rights = rights;
        }
        Ok(self)
    }
}

struct Slot {
    generation: u32,
    handle: Option<Handle>,
}

#[derive(Default)]
struct Slots {
    slots: Vec<Slot>,
    free: Vec<usize>,
}

/// A process's handles. A value has its two low bits set, like every Zircon
/// handle, then a slot number, then a count that tells a slot's uses apart.
pub(super) struct HandleTable {
    /// Tells the table's handles from those of other tables.
    pub id: u64,
    slots: IrqSpinLock<Slots>,
}

const SLOT_BITS: u32 = 18;
const GENERATIONS: u32 = 1 << (32 - 2 - SLOT_BITS);

impl Slots {
    fn find(&mut self, value: u32) -> Result<(usize, &mut Slot)> {
        let index = (value >> 2) as usize & ((1 << SLOT_BITS) - 1);
        self.slots
            .get_mut(index)
            .filter(|slot| {
                value & 3 == 3
                    && slot.generation == value >> (2 + SLOT_BITS)
                    && slot.handle.is_some()
            })
            .map(|slot| (index, slot))
            .ok_or(Status::BadHandle)
    }
}

impl HandleTable {
    pub(super) fn new() -> Self {
        Self {
            id: next_koid(),
            slots: IrqSpinLock::new(Slots::default()),
        }
    }

    pub(super) fn insert(&self, handle: Handle) -> Result<u32> {
        let mut table = self.slots.lock();
        let index = match table.free.pop() {
            Some(index) => index,
            None if table.slots.len() < 1 << SLOT_BITS => {
                table.slots.push(Slot {
                    generation: 0,
                    handle: None,
                });
                table.slots.len() - 1
            }
            None => return Err(Status::NoResources),
        };
        let slot = &mut table.slots[index];
        slot.handle = Some(handle);
        Ok(slot.generation << (2 + SLOT_BITS) | (index as u32) << 2 | 3)
    }

    pub(super) fn remove(&self, value: u32) -> Result<Handle> {
        let mut table = self.slots.lock();
        let (index, slot) = table.find(value)?;
        let handle = slot.handle.take().ok_or(Status::BadHandle)?;
        slot.generation = (slot.generation + 1) % GENERATIONS;
        table.free.push(index);
        drop(table);
        handle.object.base().signals.forget((self.id, value));
        Ok(handle)
    }

    pub(super) fn get(&self, value: u32) -> Result<Handle> {
        let mut table = self.slots.lock();
        let (_, slot) = table.find(value)?;
        slot.handle.clone().ok_or(Status::BadHandle)
    }

    /// The object of type `T` behind `value`, and the handle's rights, which
    /// have to include `rights`.
    pub(super) fn object<T: TryFrom<Object, Error = Status>>(
        &self,
        value: u32,
        rights: u32,
    ) -> Result<(T, u32)> {
        let handle = self.get(value)?;
        let object = handle.object.try_into()?;
        if rights & !handle.rights != 0 {
            return Err(Status::AccessDenied);
        }
        Ok((object, handle.rights))
    }

    /// Close every handle.
    pub(super) fn clear(&self) {
        let table = core::mem::take(&mut *self.slots.lock());
        for (index, slot) in table.slots.into_iter().enumerate() {
            if let Some(handle) = slot.handle {
                let value = slot.generation << (2 + SLOT_BITS) | (index as u32) << 2 | 3;
                handle.object.base().signals.forget((self.id, value));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn handles_are_checked_for_reuse_type_and_rights() {
        let table = HandleTable::new();
        let log = || {
            Handle::new(
                Object::DebugLog(Arc::new(DebugLog { base: Base::new(0) })),
                rights::LOG,
            )
        };
        let first = table.insert(log()).unwrap();
        assert_eq!(first & 3, 3);
        assert!(table.object::<Arc<DebugLog>>(first, rights::WRITE).is_ok());
        assert_eq!(
            table.object::<Arc<DebugLog>>(first, rights::READ).err(),
            Some(Status::AccessDenied)
        );
        assert_eq!(
            table.object::<Arc<Vmo>>(first, 0).err(),
            Some(Status::WrongType)
        );
        assert!(table.remove(first).is_ok());
        let second = table.insert(log()).unwrap();
        assert_ne!(first, second);
        for bad in [first, second & !1, second + 4, 0] {
            assert_eq!(table.get(bad).err(), Some(Status::BadHandle));
        }
        assert!(
            log()
                .restrict(rights::WRITE)
                .is_ok_and(|handle| handle.rights == rights::WRITE)
        );
        assert!(log().restrict(rights::READ).is_err());
    }

    #[test_case]
    fn names_are_cut_and_terminated() {
        let base = Base::new(0);
        base.set_name(b"abc\0def");
        assert_eq!(base.name()[..5], *b"abc\0\0");
        base.set_name(&[b'x'; 40]);
        assert_eq!(base.name()[30..], [b'x', 0]);
    }
}
