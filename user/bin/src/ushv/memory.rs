//! The RAM of the guest, which its vCPUs access at any time.

#[cfg(target_arch = "riscv64")]
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, Ordering};
use scarlet_std::handle::capability::memory_mapping::{flags, mmap_anonymous, prot};

/// An address range outside of RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfRange;

pub struct GuestMemory {
    base: u64,
    size: u64,
    host: *mut u8,
}

// SAFETY: the mapping belongs to this process for as long as it lives, and it is
// only accessed through raw pointers, as the guest changes it as well.
unsafe impl Send for GuestMemory {}
// SAFETY: as above.
unsafe impl Sync for GuestMemory {}

impl GuestMemory {
    /// Map zeroed memory for the guest physical range from `base` on.
    pub fn new(base: u64, size: u64) -> Option<Self> {
        let length = usize::try_from(size).ok()?;
        // SAFETY: this adds a mapping where there is none. It stays until the
        // process ends.
        let host =
            unsafe { mmap_anonymous(0, length, prot::READ | prot::WRITE, flags::PRIVATE) }.ok()?;
        Some(Self {
            base,
            size,
            host: host as *mut u8,
        })
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn end(&self) -> u64 {
        self.base + self.size
    }

    pub fn host_address(&self) -> u64 {
        self.host as u64
    }

    /// Where the process has `length` bytes from `address` on.
    fn translate(&self, address: u64, length: usize) -> Result<*mut u8, OutOfRange> {
        let offset = address.checked_sub(self.base).ok_or(OutOfRange)?;
        let end = offset.checked_add(length as u64).ok_or(OutOfRange)?;
        if end > self.size {
            return Err(OutOfRange);
        }
        // SAFETY: the offset is within the mapping.
        Ok(unsafe { self.host.add(offset as usize) })
    }

    pub fn write(&self, address: u64, data: &[u8]) -> Result<(), OutOfRange> {
        let target = self.translate(address, data.len())?;
        // SAFETY: the target is mapped, and no Rust object is in guest memory.
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), target, data.len()) };
        Ok(())
    }

    pub fn read(&self, address: u64, data: &mut [u8]) -> Result<(), OutOfRange> {
        let source = self.translate(address, data.len())?;
        // SAFETY: as above.
        unsafe { core::ptr::copy_nonoverlapping(source, data.as_mut_ptr(), data.len()) };
        Ok(())
    }

    pub fn read_array<const N: usize>(&self, address: u64) -> Result<[u8; N], OutOfRange> {
        let mut data = [0; N];
        self.read(address, &mut data)?;
        Ok(data)
    }

    #[cfg(target_arch = "riscv64")]
    pub fn read_vec(&self, address: u64, length: usize) -> Result<Vec<u8>, OutOfRange> {
        self.translate(address, length)?;
        let mut data = alloc::vec![0; length];
        self.read(address, &mut data)?;
        Ok(data)
    }

    fn atomic(&self, address: u64) -> Result<&AtomicU16, OutOfRange> {
        if address % 2 != 0 {
            return Err(OutOfRange);
        }
        let pointer = self.translate(address, 2)?;
        // SAFETY: it is mapped and aligned, as the mapping starts at a page.
        Ok(unsafe { AtomicU16::from_ptr(pointer.cast()) })
    }

    /// Read an index before what it covers.
    pub fn load_u16(&self, address: u64) -> Result<u16, OutOfRange> {
        Ok(u16::from_le(self.atomic(address)?.load(Ordering::Acquire)))
    }

    /// Write an index after what it covers.
    pub fn store_u16(&self, address: u64, value: u16) -> Result<(), OutOfRange> {
        self.atomic(address)?
            .store(value.to_le(), Ordering::Release);
        Ok(())
    }
}
