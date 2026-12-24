//! Guest address spaces: run user code in another address space, one trap at a
//! time (independent of [`crate::hypervisor`], and needing no virtualization
//! hardware).
//!
//! `GuestSpaceCreate` returns a handle to an empty address space.
//! `GuestSpaceMap` puts parts of shared memory objects into it, and
//! `GuestSpaceUnmap` takes them out again. `GuestSpaceRun` gives the calling
//! thread to the guest: it continues at EL0 in that address space, with the
//! registers of a [`GuestState`], until the guest traps or
//! `GuestSpaceInterrupt` stops it. The kernel resolves accesses the mappings
//! allow by itself; every other synchronous exception, a system call included,
//! ends the run and is reported as the hardware described it.

/// How many threads can be in one guest address space at a time.
pub const GUEST_SPACE_SLOTS: usize = 64;

/// [`GuestState::exit`]: the guest took a synchronous exception, described by
/// `syndrome` and `address`.
pub const GUEST_EXIT_TRAP: u64 = 0;
/// [`GuestState::exit`]: an interrupt request, or an event for the calling
/// thread, stopped the guest. It can happen without either.
pub const GUEST_EXIT_INTERRUPTED: u64 = 1;

/// A guest thread's registers: read when a run begins, written when it ends.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct GuestState {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    /// Only the condition flags, bits 31 to 28.
    pub pstate: u64,
    /// TPIDR_EL0.
    pub tls: u64,
    pub fpcr: u64,
    pub fpsr: u64,
    /// Output: a `GUEST_EXIT_` value.
    pub exit: u64,
    /// Output: ESR_EL1 for a trap.
    pub syndrome: u64,
    /// Output: FAR_EL1 for a trap.
    pub address: u64,
    pub q: [u128; 32],
}

impl GuestState {
    pub const fn new() -> Self {
        Self {
            x: [0; 31],
            sp: 0,
            pc: 0,
            pstate: 0,
            tls: 0,
            fpcr: 0,
            fpsr: 0,
            exit: 0,
            syndrome: 0,
            address: 0,
            q: [0; 32],
        }
    }
}

impl Default for GuestState {
    fn default() -> Self {
        Self::new()
    }
}

const _: () = assert!(core::mem::size_of::<GuestState>() == 832);

/// Permission bits of a [`GuestMapping`], limited by those of its object.
pub const GUEST_MAP_READ: u32 = 1;
pub const GUEST_MAP_WRITE: u32 = 2;
pub const GUEST_MAP_EXECUTE: u32 = 4;

/// One mapping for `GuestSpaceMap`, replacing what the range held before.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GuestMapping {
    /// Where the guest sees it; page-aligned, like `length` and `offset`.
    pub address: u64,
    pub length: u64,
    /// The offset in the shared memory object.
    pub offset: u64,
    /// The handle of a shared memory object. The mapping keeps its memory.
    pub memory: u32,
    pub permissions: u32,
}
