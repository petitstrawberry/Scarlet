//! Scarlet as the host: its shared memory objects and address spaces.
//!
//! A guest runs on the thread that asks for it, which enters the address space
//! the host keeps for the guest and comes back with its traps. So there is
//! neither a worker process nor a rewritten instruction. The host may itself be a hosted kernel.

pub use scarlet_abi::address_space::{AddressSpaceMapping, LEAVE_REQUESTED, ThreadState};
use scarlet_sys::{Syscall, syscall0, syscall1, syscall2, syscall3, syscall6};
use std::{ffi::c_void, io, ptr::NonNull};

const PROT_NONE: usize = 0;
const PROT_READ_WRITE: usize = 3;
const PERMISSIONS_ALL: usize = 7;
const MAP_SHARED: usize = 0x01;
const MAP_PRIVATE: usize = 0x02;
const MAP_FIXED: usize = 0x10;
const MAP_ANONYMOUS: usize = 0x20;

/// `AddressSpaceMap` takes at most this many mappings.
const MAP_BATCH: usize = 1024;

fn check(result: usize, operation: &str) -> io::Result<usize> {
    if result == usize::MAX {
        return Err(io::Error::other(format!("{operation} failed")));
    }
    Ok(result)
}

struct Handle(usize);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and not used again.
        unsafe { syscall1(Syscall::HandleClose, self.0) };
    }
}

/// A shared memory object of the host.
pub struct Backing(Handle);

impl Backing {
    pub fn new(len: usize) -> io::Result<Self> {
        // SAFETY: no pointer arguments.
        let handle = unsafe { syscall2(Syscall::SharedMemoryCreate, len, PERMISSIONS_ALL) };
        check(handle, "SharedMemoryCreate").map(|handle| Self(Handle(handle)))
    }

    /// The object's handle, for an [`AddressSpaceMapping`].
    pub fn handle(&self) -> u32 {
        self.0.0 as u32
    }

    /// Map the first `len` bytes readable and writable, at `address` if given.
    ///
    /// # Safety
    /// The caller owns the pages at `address`, which the mapping replaces.
    pub(crate) unsafe fn map(
        &self,
        address: Option<NonNull<c_void>>,
        len: usize,
    ) -> io::Result<NonNull<c_void>> {
        let fixed = if address.is_some() { MAP_FIXED } else { 0 };
        let address = address.map_or(0, |address| address.as_ptr().addr());
        // SAFETY: as the caller promises.
        unsafe { map(self.0.0, address, len, PROT_READ_WRITE, MAP_SHARED | fixed) }
    }
}

unsafe fn map(
    handle: usize,
    address: usize,
    len: usize,
    protection: usize,
    flags: usize,
) -> io::Result<NonNull<c_void>> {
    // SAFETY: as the caller promises for a fixed address.
    let address = unsafe {
        syscall6(
            Syscall::MemoryMap,
            handle,
            address,
            len,
            protection,
            flags,
            0,
        )
    };
    let address = check(address, "MemoryMap")?;
    NonNull::new(std::ptr::with_exposed_provenance_mut(address))
        .ok_or_else(|| io::Error::other("Memory mapped at the null address"))
}

/// Reserve address space without memory.
pub(crate) fn reserve(len: usize) -> io::Result<NonNull<c_void>> {
    // SAFETY: the host chooses unused addresses.
    unsafe { map(0, 0, len, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS) }
}

/// Give part of a reservation private memory.
///
/// # Safety
/// The caller owns the range, whose contents are lost.
pub(crate) unsafe fn commit(address: NonNull<c_void>, len: usize) -> io::Result<()> {
    let flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
    // SAFETY: as the caller promises.
    unsafe { map(0, address.as_ptr().addr(), len, PROT_READ_WRITE, flags) }.map(|_| ())
}

/// # Safety
/// The caller owns the range and no longer uses it.
pub(crate) unsafe fn unmap(address: NonNull<c_void>, len: usize) {
    // SAFETY: as the caller promises.
    unsafe { syscall2(Syscall::MemoryUnmap, address.as_ptr().addr(), len) };
}

/// Fill `buffer` with random bytes, returning how many there are.
pub fn random(buffer: &mut [u8]) -> usize {
    // SAFETY: the buffer is writable for its length.
    let count = unsafe {
        syscall3(
            Syscall::GetRandom,
            buffer.as_mut_ptr().expose_provenance(),
            buffer.len(),
            0,
        )
    };
    if count > buffer.len() { 0 } else { count }
}

/// An address space of the host for guest code.
pub struct AddressSpace(Handle);

impl AddressSpace {
    pub fn new() -> io::Result<Self> {
        // SAFETY: no arguments.
        check(
            unsafe { syscall0(Syscall::AddressSpaceCreate) },
            "AddressSpaceCreate",
        )
        .map(|handle| Self(Handle(handle)))
    }

    pub fn map(&self, mappings: &[AddressSpaceMapping]) -> io::Result<()> {
        for batch in mappings.chunks(MAP_BATCH) {
            // SAFETY: the array lives across the call.
            let result = unsafe {
                syscall3(
                    Syscall::AddressSpaceMap,
                    self.0.0,
                    batch.as_ptr().expose_provenance(),
                    batch.len(),
                )
            };
            check(result, "AddressSpaceMap")?;
        }
        Ok(())
    }

    /// Once this returns, no guest thread can use what the range mapped.
    pub fn unmap(&self, address: usize, len: usize) -> io::Result<()> {
        // SAFETY: this changes only the guest's address space.
        let result = unsafe { syscall3(Syscall::AddressSpaceUnmap, self.0.0, address, len) };
        check(result, "AddressSpaceUnmap").map(|_| ())
    }

    /// Go on with the registers of `state` in this address space, until a trap
    /// there or [`Thread::leave`] ends it.
    pub fn enter(&self, state: &mut ThreadState) -> io::Result<()> {
        // SAFETY: the state is exclusively borrowed across the call, and the
        // guest can reach nothing of this process but the objects mapped.
        let result = unsafe {
            syscall2(
                Syscall::AddressSpaceEnter,
                self.0.0,
                (state as *mut ThreadState).expose_provenance(),
            )
        };
        check(result, "AddressSpaceEnter").map(|_| ())
    }
}

/// A thread of this process, by the host's ID for it.
#[derive(Clone, Copy, Debug)]
pub struct Thread(usize);

impl Thread {
    pub fn current() -> Self {
        // SAFETY: no arguments. Scarlet answers with the ID of the thread.
        Self(unsafe { syscall0(Syscall::Getpid) })
    }

    /// Have it leave the address space it is in, or the next one it enters.
    pub fn leave(self) -> io::Result<()> {
        // SAFETY: no pointer arguments.
        let result = unsafe { syscall1(Syscall::AddressSpaceLeave, self.0) };
        check(result, "AddressSpaceLeave").map(|_| ())
    }
}

/// Clean data and invalidate instructions to the point of unification.
///
/// # Safety
/// The range must belong to a readable mapping.
pub(crate) unsafe fn synchronize_instructions(start: usize, len: usize) {
    use std::arch::asm;

    let cache_type: usize;
    // SAFETY: Scarlet lets user code read CTR_EL0 and maintain its caches.
    unsafe { asm!("mrs {}, ctr_el0", out(reg) cache_type, options(nomem, nostack)) };
    let end = start + len;
    let data_line = 4usize << (cache_type >> 16 & 0xf);
    for line in (start & !(data_line - 1)..end).step_by(data_line) {
        // SAFETY: as the caller promises.
        unsafe { asm!("dc cvau, {}", in(reg) line, options(nostack)) };
    }
    // SAFETY: a barrier.
    unsafe { asm!("dsb ish", options(nostack)) };
    let instruction_line = 4usize << (cache_type & 0xf);
    for line in (start & !(instruction_line - 1)..end).step_by(instruction_line) {
        // SAFETY: as the caller promises.
        unsafe { asm!("ic ivau, {}", in(reg) line, options(nostack)) };
    }
    // SAFETY: barriers.
    unsafe { asm!("dsb ish", "isb", options(nostack)) };
}
