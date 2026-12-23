//! Split virtqueues, as in section 2.7 of the VIRTIO specification 1.2.

use alloc::vec::Vec;

use crate::memory::{GuestMemory, OutOfRange};

pub const MAX_SIZE: u16 = 256;

const DESCRIPTOR_NEXT: u16 = 1;
const DESCRIPTOR_WRITE: u16 = 2;
const AVAILABLE_NO_INTERRUPT: u16 = 1;

/// The driver has set up something that the device cannot follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Broken;

impl From<OutOfRange> for Broken {
    fn from(_: OutOfRange) -> Self {
        Self
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Queue {
    pub size: u16,
    pub ready: bool,
    pub descriptors: u64,
    pub available: u64,
    pub used: u64,
    next_available: u16,
    next_used: u16,
}

/// A buffer of the guest, or what is left of it.
#[derive(Debug, Clone, Copy)]
struct Buffer {
    address: u64,
    length: u32,
}

/// The buffers of one request: first those the device reads, then those it
/// writes.
pub struct Chain<'a> {
    memory: &'a GuestMemory,
    head: u16,
    readable: Vec<Buffer>,
    writable: Vec<Buffer>,
    written: u32,
}

fn total(buffers: &[Buffer]) -> usize {
    buffers.iter().map(|buffer| buffer.length as usize).sum()
}

/// Do something with as many of the first `length` bytes as there are, piece by
/// piece, and take them off the buffers.
fn consume(
    buffers: &mut Vec<Buffer>,
    length: usize,
    mut each: impl FnMut(u64, core::ops::Range<usize>) -> Result<(), OutOfRange>,
) -> Result<usize, OutOfRange> {
    let mut done = 0;
    while done < length
        && let Some(buffer) = buffers.first_mut()
    {
        let count = (length - done).min(buffer.length as usize);
        each(buffer.address, done..done + count)?;
        done += count;
        buffer.address += count as u64;
        buffer.length -= count as u32;
        if buffer.length == 0 {
            buffers.remove(0);
        }
    }
    Ok(done)
}

impl Chain<'_> {
    pub fn readable(&self) -> usize {
        total(&self.readable)
    }

    pub fn writable(&self) -> usize {
        total(&self.writable)
    }

    /// Read the next bytes of the request. The result tells how many.
    pub fn read(&mut self, data: &mut [u8]) -> Result<usize, Broken> {
        let memory = self.memory;
        Ok(consume(
            &mut self.readable,
            data.len(),
            |address, range| memory.read(address, &mut data[range]),
        )?)
    }

    /// Append to the response. The result tells how much of `data` had room.
    pub fn write(&mut self, data: &[u8]) -> Result<usize, Broken> {
        let memory = self.memory;
        let count = consume(&mut self.writable, data.len(), |address, range| {
            memory.write(address, &data[range])
        })?;
        self.written += count as u32;
        Ok(count)
    }
}

impl Queue {
    /// Take the next request that the driver has made available.
    pub fn pop<'a>(&mut self, memory: &'a GuestMemory) -> Result<Option<Chain<'a>>, Broken> {
        if !self.ready || memory.load_u16(self.available + 2)? == self.next_available {
            return Ok(None);
        }
        let slot = u64::from(self.next_available % self.size);
        let head = memory.load_u16(self.available + 4 + 2 * slot)?;
        let mut chain = Chain {
            memory,
            head,
            readable: Vec::new(),
            writable: Vec::new(),
            written: 0,
        };
        let mut index = head;
        // A chain that is longer than the queue has a loop.
        for _ in 0..self.size {
            if index >= self.size {
                return Err(Broken);
            }
            let descriptor: [u8; 16] =
                memory.read_array(self.descriptors + 16 * u64::from(index))?;
            let field = |at: usize| u16::from_le_bytes([descriptor[at], descriptor[at + 1]]);
            let buffer = Buffer {
                address: u64::from_le_bytes(descriptor[..8].try_into().unwrap()),
                length: u32::from_le_bytes(descriptor[8..12].try_into().unwrap()),
            };
            let flags = field(12);
            if flags & DESCRIPTOR_WRITE != 0 {
                chain.writable.push(buffer);
            } else if chain.writable.is_empty() {
                chain.readable.push(buffer);
            } else {
                return Err(Broken);
            }
            if flags & DESCRIPTOR_NEXT == 0 {
                self.next_available = self.next_available.wrapping_add(1);
                chain.readable.retain(|buffer| buffer.length != 0);
                chain.writable.retain(|buffer| buffer.length != 0);
                return Ok(Some(chain));
            }
            index = field(14);
        }
        Err(Broken)
    }

    /// Give a request back to the driver. The result tells whether it wants an
    /// interrupt.
    pub fn push(&mut self, chain: Chain<'_>) -> Result<bool, Broken> {
        let memory = chain.memory;
        let slot = u64::from(self.next_used % self.size);
        let mut element = [0; 8];
        element[..4].copy_from_slice(&u32::from(chain.head).to_le_bytes());
        element[4..].copy_from_slice(&chain.written.to_le_bytes());
        memory.write(self.used + 4 + 8 * slot, &element)?;
        self.next_used = self.next_used.wrapping_add(1);
        memory.store_u16(self.used + 2, self.next_used)?;
        // The driver enables interrupts before it looks at the index again.
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        Ok(memory.load_u16(self.available)? & AVAILABLE_NO_INTERRUPT == 0)
    }
}
