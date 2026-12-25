//! Address spaces that a thread can enter and leave again.
//!
//! `AddressSpaceCreate` returns a handle to an empty address space.
//! `AddressSpaceMap` puts parts of shared memory objects into it, and
//! `AddressSpaceUnmap` takes them out again. With `AddressSpaceEnter` the
//! calling thread goes on at EL0 in that address space, with the registers of a
//! [`ThreadState`]. It is still the same thread, and any number can be in one
//! address space. The call returns when the thread leaves: at its next
//! synchronous exception, or because another thread of the process asked for it
//! with `AddressSpaceLeave`, which takes the ID that `Getpid` returns in the
//! thread to leave.
//!
//! The kernel resolves accesses that the mappings allow. It acts on nothing
//! else the thread does there: a system call too is an exception, which the
//! caller of `AddressSpaceEnter` gets as the hardware described it.

/// [`ThreadState::reason`]: the thread took a synchronous exception, described
/// by `syndrome` and `address`.
pub const LEAVE_TRAP: u64 = 0;
/// [`ThreadState::reason`]: `AddressSpaceLeave`, or an event for the thread,
/// ended the stay. It can happen without either.
pub const LEAVE_REQUESTED: u64 = 1;

/// A thread's registers in the address space: read when it enters, written when
/// it leaves.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct ThreadState {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    /// Only the condition flags, bits 31 to 28.
    pub pstate: u64,
    /// TPIDR_EL0.
    pub tls: u64,
    pub fpcr: u64,
    pub fpsr: u64,
    /// Output: a `LEAVE_` value.
    pub reason: u64,
    /// Output: ESR_EL1 for a trap.
    pub syndrome: u64,
    /// Output: FAR_EL1 for a trap.
    pub address: u64,
    pub q: [u128; 32],
}

impl ThreadState {
    pub const fn new() -> Self {
        Self {
            x: [0; 31],
            sp: 0,
            pc: 0,
            pstate: 0,
            tls: 0,
            fpcr: 0,
            fpsr: 0,
            reason: 0,
            syndrome: 0,
            address: 0,
            q: [0; 32],
        }
    }
}

impl Default for ThreadState {
    fn default() -> Self {
        Self::new()
    }
}

const _: () = assert!(core::mem::size_of::<ThreadState>() == 832);

/// Permission bits of a [`AddressSpaceMapping`], limited by those of its object.
pub const ADDRESS_SPACE_READ: u32 = 1;
pub const ADDRESS_SPACE_WRITE: u32 = 2;
pub const ADDRESS_SPACE_EXECUTE: u32 = 4;

/// One mapping for `AddressSpaceMap`, replacing what the range held before.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AddressSpaceMapping {
    /// Where it goes; page-aligned, like `length` and `offset`.
    pub address: u64,
    pub length: u64,
    /// The offset in the shared memory object.
    pub offset: u64,
    /// The handle of a shared memory object. The mapping keeps its memory.
    pub memory: u32,
    pub permissions: u32,
}
