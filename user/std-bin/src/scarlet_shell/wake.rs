//! Lets a service loop sleep until something it reads has changed.
use scarlet_ui::StateId;
use scarlet_ui::prelude::State;
use scarlet_ui::state::{Listenable, SubscriptionId};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Longest event wait of a loop with nothing due.
pub(super) const IDLE_WAIT: Duration = Duration::from_secs(30);

/// Time left until `deadline`, for use as a wait timeout.
pub(super) fn until(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// A state whose identity survives cloning, for [`Watch::follow`].
pub(super) struct Watched {
    id: StateId,
    state: Box<dyn Listenable>,
}

pub(super) fn watched<T: Clone + 'static>(state: &State<T>) -> Watched {
    Watched {
        id: state.id(),
        state: Box::new(state.clone()),
    }
}

/// Calls `wake` after each change of the states it follows, until dropped.
///
/// The loop that sets a followed state itself is woken for that change too, so
/// it must reach a pass that changes nothing.
pub(super) struct Watch {
    wake: Arc<dyn Fn() + Send + Sync>,
    subscriptions: Vec<(Watched, SubscriptionId)>,
}

impl Watch {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            wake: Arc::new(wake),
            subscriptions: Vec::new(),
        }
    }

    /// Follow exactly `states`, keeping the subscriptions that already exist.
    ///
    /// Call this before reading the states: a change made after the read then
    /// always ends the next wait.
    pub fn follow(&mut self, states: impl IntoIterator<Item = Watched>) {
        let mut previous = std::mem::take(&mut self.subscriptions);
        for watched in states {
            if self
                .subscriptions
                .iter()
                .any(|(old, _)| old.id == watched.id)
            {
                continue;
            }
            let known = previous.iter().position(|(old, _)| old.id == watched.id);
            self.subscriptions.push(match known {
                Some(index) => previous.swap_remove(index),
                None => {
                    let subscription = watched.state.subscribe_any(self.wake.clone());
                    (watched, subscription)
                }
            });
        }
        unsubscribe(previous);
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        unsubscribe(std::mem::take(&mut self.subscriptions));
    }
}

fn unsubscribe(subscriptions: Vec<(Watched, SubscriptionId)>) {
    for (watched, subscription) in subscriptions {
        watched.state.unsubscribe(subscription);
    }
}

/// The wait of a loop that has no compositor connection to wait on.
#[derive(Clone, Default)]
pub(super) struct Signal(Arc<(Mutex<bool>, Condvar)>);

impl Signal {
    /// End the current wait, or make the next one return at once.
    pub fn raise(&self) {
        let (raised, changed) = &*self.0;
        *raised.lock().unwrap_or_else(PoisonError::into_inner) = true;
        changed.notify_one();
    }

    /// Wait until raised or until `timeout` has passed.
    pub fn wait(&self, timeout: Duration) {
        let (raised, changed) = &*self.0;
        let guard = raised.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut guard, _) = changed
            .wait_timeout_while(guard, timeout, |raised| !*raised)
            .unwrap_or_else(PoisonError::into_inner);
        *guard = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarlet_ui::state::generate_state_id;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn a_watch_follows_only_its_current_states() {
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = wakes.clone();
        let mut watch = Watch::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        let kept = State::new(generate_state_id(), 0);
        let dropped = State::new(generate_state_id(), String::new());
        watch.follow([watched(&kept), watched(&dropped)]);
        watch.follow([watched(&kept)]);
        dropped.set("ignored".into());
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
        kept.set(1);
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        drop(watch);
        kept.set(2);
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_signal_raised_before_the_wait_is_not_lost() {
        let signal = Signal::default();
        signal.raise();
        let start = Instant::now();
        signal.wait(Duration::from_secs(60));
        assert!(start.elapsed() < Duration::from_secs(30));
        signal.wait(Duration::from_millis(1));
    }

    #[test]
    fn a_state_change_on_another_thread_ends_the_wait() {
        let signal = Signal::default();
        let state = State::new(generate_state_id(), 0);
        let raise = signal.clone();
        let mut watch = Watch::new(move || raise.raise());
        watch.follow([watched(&state)]);
        let start = Instant::now();
        let writer = std::thread::spawn(move || state.set(1));
        signal.wait(Duration::from_secs(60));
        assert!(start.elapsed() < Duration::from_secs(30));
        writer.join().unwrap();
    }
}
