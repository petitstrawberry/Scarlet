//! A source of random numbers for the guest.

use scarlet_std::fs::File;
use scarlet_std::sync::Mutex;

use super::{Broken, Chain, VirtioDevice};

pub struct Rng(Mutex<File>);

impl Rng {
    /// `None` if the host has no random numbers.
    pub fn new() -> Option<Self> {
        File::open("/dev/random")
            .ok()
            .map(|file| Self(Mutex::new(file)))
    }
}

impl VirtioDevice for Rng {
    const ID: u32 = 4;
    const QUEUES: usize = 1;

    fn handle(&self, _queue: usize, request: &mut Chain<'_>) -> Result<(), Broken> {
        let mut buffer = [0; 256];
        // A request may get less than it asks for, but not nothing.
        let wanted = request.writable().min(buffer.len());
        let count = self.0.lock().read(&mut buffer[..wanted]);
        request.write(&buffer[..count.unwrap_or(0)])?;
        Ok(())
    }
}
