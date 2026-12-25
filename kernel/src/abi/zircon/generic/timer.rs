//! Timers: objects that assert a signal at a time.

use super::object::{Base, signal};
use crate::{
    sync::IrqSpinLock,
    timer::{TimerHandle, TimerHandler, TimerPrecision, add_timer, cancel_timer, get_time_ns},
};
use alloc::sync::Arc;

pub(super) struct Timer {
    pub base: Base,
    armed: IrqSpinLock<Armed>,
}

#[derive(Default)]
struct Armed {
    /// Tells an expiry from one that `set` or `cancel` came too late to stop.
    count: usize,
    handle: Option<TimerHandle>,
}

impl Timer {
    pub(super) fn new() -> Self {
        Self {
            base: Base::new(0),
            armed: IrqSpinLock::new(Armed::default()),
        }
    }

    /// Fire at `deadline`, a time of the monotonic clock, and not when it was
    /// set to before.
    pub(super) fn set(self: &Arc<Self>, deadline: i64, precision: TimerPrecision) {
        let mut armed = self.armed.lock();
        self.disarm(&mut armed);
        let deadline = deadline.max(0) as u64;
        if deadline <= get_time_ns() {
            self.base.signals.update(0, signal::SIGNALED);
        } else if deadline != i64::MAX as u64 {
            let handler: Arc<dyn TimerHandler> = self.clone();
            armed.handle = Some(add_timer(deadline, precision, &handler, armed.count));
        }
    }

    pub(super) fn cancel(&self) {
        self.disarm(&mut self.armed.lock());
    }

    fn disarm(&self, armed: &mut Armed) {
        armed.count = armed.count.wrapping_add(1);
        if let Some(handle) = armed.handle.take() {
            cancel_timer(handle);
        }
        self.base.signals.update(signal::SIGNALED, 0);
    }
}

impl TimerHandler for Timer {
    fn on_timer_expired(self: Arc<Self>, count: usize) {
        let mut armed = self.armed.lock();
        if armed.count == count {
            armed.handle = None;
            self.base.signals.update(0, signal::SIGNALED);
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(handle) = self.armed.lock().handle.take() {
            cancel_timer(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn an_expiry_that_was_called_off_does_nothing() {
        let timer = Arc::new(Timer::new());
        let far = get_time_ns() as i64 + 3_600_000_000_000;
        timer.set(far, TimerPrecision::Normal);
        let stale = timer.armed.lock().count;
        timer.set(far, TimerPrecision::Normal);
        timer.clone().on_timer_expired(stale);
        assert_eq!(timer.base.signals.get(), 0);
        timer.clone().on_timer_expired(stale + 1);
        assert_eq!(timer.base.signals.get(), signal::SIGNALED);
        timer.cancel();
        assert_eq!(timer.base.signals.get(), 0);
        timer.set(0, TimerPrecision::Normal);
        assert_eq!(timer.base.signals.get(), signal::SIGNALED);
    }
}
