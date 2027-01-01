//! Objects that carry a program's output and input.

use super::{
    object::{Base, signal},
    status::{Result, Status},
};
use crate::object::{KernelObject, capability::StreamError};

/// A debug log. What is written to it goes to the kernel's console.
pub(super) struct DebugLog {
    pub base: Base,
}

/// One of the standard streams a process inherits from Scarlet, as a socket.
///
/// A read blocks where a socket's would return `ZX_ERR_SHOULD_WAIT`.
pub(super) struct Stream {
    pub base: Base,
    stream: KernelObject,
}

impl Stream {
    pub(super) fn new(stream: KernelObject) -> Self {
        Self {
            base: Base::new(signal::READABLE | signal::WRITABLE),
            stream,
        }
    }

    pub(super) fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        let stream = self.stream.as_stream().ok_or(Status::NotSupported)?;
        match stream.read(buffer) {
            // The end of the stream.
            Ok(0) if !buffer.is_empty() => Err(Status::PeerClosed),
            result => result.map_err(status),
        }
    }

    pub(super) fn write(&self, bytes: &[u8]) -> Result<usize> {
        let stream = self.stream.as_stream().ok_or(Status::NotSupported)?;
        stream.write(bytes).map_err(status)
    }
}

fn status(error: StreamError) -> Status {
    match error {
        StreamError::WouldBlock => Status::ShouldWait,
        StreamError::BrokenPipe | StreamError::Closed => Status::PeerClosed,
        StreamError::Interrupted => Status::Restart,
        _ => Status::Io,
    }
}
