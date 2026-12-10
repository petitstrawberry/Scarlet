//! The status `WaitChild` (native syscall 9) writes for a child.
//!
//! Eight bytes: a 32-bit kind, then a 32-bit value, both little-endian. The
//! value of an exit is its status; of a signal or a stop, the POSIX signal
//! number, whichever ABI caused it. `Waitpid` (5) writes a bare status
//! instead, in which a stop (0x7f) cannot be told from exit status 127 and
//! a signal from an exit with 128 plus its number.

/// How a child that a waiter reports ended or stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitStatus {
    /// The child exited with this status.
    Exited(i32),
    /// A signal ended the child.
    Signaled(u8),
    /// A signal stopped the child, which may be continued.
    Stopped(u8),
}

impl WaitStatus {
    pub const ENCODED_SIZE: usize = 8;
    pub const EXITED: u32 = 1;
    pub const SIGNALED: u32 = 2;
    pub const STOPPED: u32 = 3;

    pub const fn encode(self) -> [u8; Self::ENCODED_SIZE] {
        let (kind, value) = match self {
            Self::Exited(status) => (Self::EXITED, status as u32),
            Self::Signaled(signal) => (Self::SIGNALED, signal as u32),
            Self::Stopped(signal) => (Self::STOPPED, signal as u32),
        };
        let kind = kind.to_le_bytes();
        let value = value.to_le_bytes();
        [
            kind[0], kind[1], kind[2], kind[3], value[0], value[1], value[2], value[3],
        ]
    }

    /// The status `bytes` hold, or `None` for an unknown kind or a signal
    /// number that does not fit a byte.
    pub fn decode(bytes: &[u8; Self::ENCODED_SIZE]) -> Option<Self> {
        let kind = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let value = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        match kind {
            Self::EXITED => Some(Self::Exited(value as i32)),
            Self::SIGNALED => u8::try_from(value).ok().map(Self::Signaled),
            Self::STOPPED => u8::try_from(value).ok().map(Self::Stopped),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::WaitStatus;

    #[test]
    fn statuses_round_trip_and_stay_distinct() {
        let statuses = [
            WaitStatus::Exited(0),
            WaitStatus::Exited(127),
            WaitStatus::Exited(-1),
            WaitStatus::Exited(137),
            WaitStatus::Signaled(9),
            WaitStatus::Stopped(20),
        ];
        for status in statuses {
            assert_eq!(WaitStatus::decode(&status.encode()), Some(status));
        }
        // The cases syscall 5 cannot separate are separate here.
        assert_ne!(
            WaitStatus::Exited(127).encode(),
            WaitStatus::Stopped(20).encode()
        );
        assert_ne!(
            WaitStatus::Exited(137).encode(),
            WaitStatus::Signaled(9).encode()
        );
    }

    #[test]
    fn layout_is_kind_then_value() {
        assert_eq!(
            WaitStatus::Stopped(20).encode(),
            [3, 0, 0, 0, 20, 0, 0, 0]
        );
        assert_eq!(
            WaitStatus::Exited(-1).encode(),
            [1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]
        );
    }

    #[test]
    fn unknown_kinds_and_wide_signals_are_refused() {
        assert_eq!(WaitStatus::decode(&[0; 8]), None);
        assert_eq!(WaitStatus::decode(&[4, 0, 0, 0, 0, 0, 0, 0]), None);
        assert_eq!(WaitStatus::decode(&[2, 0, 0, 0, 0, 1, 0, 0]), None);
    }
}
