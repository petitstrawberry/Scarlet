//! Whole-machine power transitions, separate from peripheral power/reset lines.
//!
//! Init coordinates process shutdown before entering this layer. A board owns
//! both operations through one controller and composes its PMIC/SoC drivers.
//! With no board controller, the architecture supplies its firmware default.

use alloc::sync::Arc;
use core::convert::Infallible;
use core::sync::atomic::{AtomicU8, Ordering};

pub mod wake;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    PowerOff,
    Restart,
}

/// Successful hardware transitions cannot return.
pub type PowerResult = Result<Infallible, &'static str>;

pub trait Controller: Send + Sync {
    fn name(&self) -> &'static str;
    /// Called in task context with interrupts and I/O workers available. Bound
    /// hardware waits. Report missing hardware or failure explicitly; neither
    /// error causes a second attempt through a different firmware mechanism.
    fn transition(&self, action: Action) -> PowerResult;
}

static CONTROLLER: crate::sync::Once<Arc<dyn Controller>> = crate::sync::Once::new();

/// The status init gave its power-off, for a platform that reports one.
static EXIT_STATUS: AtomicU8 = AtomicU8::new(0);

/// The status of the requested power-off: 0 unless init named one. Hosted
/// Scarlet exits with it, so a host caller sees how a guest's work ended.
pub fn exit_status() -> u8 {
    EXIT_STATUS.load(Ordering::SeqCst)
}

/// Power off, reporting `status` to a platform that can carry it.
pub fn power_off_with_status(status: u8) -> ! {
    EXIT_STATUS.store(status, Ordering::SeqCst);
    transition(Action::PowerOff)
}

/// Install the board's policy once, before userspace can request shutdown.
/// Resource drivers expose operations; they do not compete for this registry.
pub fn register(controller: Arc<dyn Controller>) -> Result<(), &'static str> {
    CONTROLLER
        .set(controller)
        .map_err(|_| "system power controller already registered")
}

fn dispatch(
    action: Action,
    controller: Option<&dyn Controller>,
    firmware: impl FnOnce(Action) -> PowerResult,
) -> PowerResult {
    match controller {
        Some(controller) => controller.transition(action),
        None => firmware(action),
    }
}

/// Execute the final transition. No registration lock is held across I/O.
/// A failed transition is terminal: init has already stopped user processes.
/// Keep kernel workers available while parked and print the failure reason.
pub fn transition(action: Action) -> ! {
    let controller = CONTROLLER.get().map(|controller| controller.as_ref());
    crate::println!(
        "[system-power] {:?} via {}",
        action,
        controller.map_or("architecture firmware", Controller::name)
    );
    let result = dispatch(action, controller, crate::arch::firmware_system_power);
    match result {
        Ok(never) => match never {},
        Err(error) => crate::println!("[system-power] {:?} failed: {}", action, error),
    }
    crate::arch::instruction::idle()
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};

    struct Board(AtomicUsize);
    impl Controller for Board {
        fn name(&self) -> &'static str {
            "test board"
        }
        fn transition(&self, action: Action) -> PowerResult {
            self.0.store(
                match action {
                    Action::PowerOff => 1,
                    Action::Restart => 2,
                },
                Ordering::SeqCst,
            );
            Err("board hardware failed")
        }
    }

    #[test_case]
    fn board_owns_both_operations_and_failure_never_falls_through() {
        let board = Board(AtomicUsize::new(0));
        for (action, expected) in [(Action::PowerOff, 1), (Action::Restart, 2)] {
            assert_eq!(
                dispatch(action, Some(&board), |_| panic!(
                    "unexpected firmware fallback"
                )),
                Err("board hardware failed")
            );
            assert_eq!(board.0.load(Ordering::SeqCst), expected);
        }
    }

    #[test_case]
    fn missing_board_uses_firmware_with_the_requested_operation() {
        for action in [Action::PowerOff, Action::Restart] {
            let result = dispatch(action, None, |received| {
                assert_eq!(received, action);
                Err("firmware unavailable")
            });
            assert_eq!(result, Err("firmware unavailable"));
        }
    }
}
