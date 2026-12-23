//! A console without the limits of a UART.

use alloc::sync::Arc;

use super::{Broken, Chain, VirtioDevice};
use crate::console::Console as Host;

pub const RECEIVE: usize = 0;

pub struct Console(Arc<Host>);

impl Console {
    pub fn new(host: Arc<Host>) -> Self {
        Self(host)
    }
}

impl VirtioDevice for Console {
    const ID: u32 = 3;
    const QUEUES: usize = 2;

    fn is_ready(&self, queue: usize) -> bool {
        queue != RECEIVE || self.0.has_input()
    }

    fn handle(&self, queue: usize, request: &mut Chain<'_>) -> Result<(), Broken> {
        let mut buffer = [0; 256];
        if queue == RECEIVE {
            let wanted = request.writable().min(buffer.len());
            let count = self.0.read(&mut buffer[..wanted]);
            request.write(&buffer[..count])?;
            return Ok(());
        }
        loop {
            match request.read(&mut buffer)? {
                0 => return Ok(()),
                count => self.0.write(&buffer[..count]),
            }
        }
    }
}
