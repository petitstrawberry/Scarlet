//! `zx_status_t` values.

/// Why a call failed. The value is what the program sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub(super) enum Status {
    NotSupported = -2,
    NoResources = -3,
    NoMemory = -4,
    InvalidArgs = -10,
    BadHandle = -11,
    WrongType = -12,
    OutOfRange = -14,
    BufferTooSmall = -15,
    BadState = -20,
    TimedOut = -21,
    ShouldWait = -22,
    Canceled = -23,
    PeerClosed = -24,
    NotFound = -25,
    AlreadyExists = -26,
    AccessDenied = -30,
    Io = -40,
    /// Not seen by programs: an event interrupted a wait. The call is made
    /// again once the event has been handled.
    Restart = i32::MIN,
}

pub(super) type Result<T> = core::result::Result<T, Status>;
