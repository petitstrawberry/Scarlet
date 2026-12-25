//! Objects that are nothing but their signals.

use super::object::{Base, signal};
use alloc::sync::{Arc, Weak};

pub(super) struct Event {
    pub base: Base,
}

/// One of two events that can signal each other.
pub(super) struct EventPair {
    pub base: Base,
    peer: Weak<EventPair>,
}

impl EventPair {
    pub(super) fn pair() -> (Arc<Self>, Arc<Self>) {
        let mut other = None;
        let first = Arc::new_cyclic(|first| {
            let second = Arc::new(Self {
                base: Base::new(0),
                peer: first.clone(),
            });
            let peer = Arc::downgrade(&second);
            other = Some(second);
            Self {
                base: Base::new(0),
                peer,
            }
        });
        (first, other.expect("made above"))
    }

    pub(super) fn peer(&self) -> Option<Arc<Self>> {
        self.peer.upgrade()
    }
}

impl Drop for EventPair {
    fn drop(&mut self) {
        if let Some(peer) = self.peer() {
            peer.base.signals.update(0, signal::PEER_CLOSED);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn an_event_learns_that_its_peer_is_gone() {
        let (first, second) = EventPair::pair();
        assert_eq!(first.peer().unwrap().base.koid, second.base.koid);
        drop(first);
        assert!(second.peer().is_none());
        assert_eq!(second.base.signals.get(), signal::PEER_CLOSED);
    }
}
