//! The client side of the SBI's nested acceleration extension, for when Scarlet
//! itself runs in a virtual machine.
//!
//! Each access to a CSR of the hypervisor extension, and each fence, would then be
//! an exit to the host. Instead, all of them stay in memory that this hart shares
//! with the host, and the single call that enters a guest hands them over. The
//! host leaves the values after the guest's exit there as well.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::guest_vcpu::GuestVcpu;
use super::mmu::{HGATP_VMID_MASK, HGATP_VMID_SHIFT};
use super::nacl::{
    AUTOSWAP_FLAGS, AUTOSWAP_HSTATUS, CSRS_PER_PAGE, DIRTY, DIRTY_WORDS, FENCE_PENDING,
    FENCE_WORDS, FENCES, FLAG_HSTATUS, MAX_FENCES, PAGES, REGISTERS, csr_index,
};
use super::nested::number;
use super::trap::HSTATUS_SPV;
use crate::arch::riscv::instruction::sbi::{self, Extension, SbiError};
use crate::environment::MAX_NUM_CPUS;
use crate::mem::page::{allocate_raw_pages, free_raw_pages};
use crate::vm::addr::virt_to_phys;

mod function {
    pub const PROBE_FEATURE: usize = 0;
    pub const SET_SHMEM: usize = 1;
    pub const SYNC_CSR: usize = 2;
    pub const SYNC_HFENCE: usize = 3;
    pub const SYNC_SRET: usize = 4;
}

/// SYNC_CSR, SYNC_HFENCE, SYNC_SRET and AUTOSWAP_CSR.
const FEATURES: usize = 4;

/// Stands for all CSRs, or all fences.
const ALL: usize = usize::MAX;

/// Whether some hart shares memory.
static IS_IN_USE: AtomicBool = AtomicBool::new(false);
/// The memory of each hart, or 0.
static MEMORY: [AtomicUsize; MAX_NUM_CPUS] = [const { AtomicUsize::new(0) }; MAX_NUM_CPUS];

/// The memory that a hart shares with the host. Only that hart uses it, with
/// interrupts masked.
#[derive(Clone, Copy)]
pub(super) struct SharedMemory(*mut u64);

/// Have the current hart use the extension if the host has all of it.
pub(super) fn init(cpu: usize) {
    if sbi::sbi_probe_extension(Extension::Nacl) != Ok(true)
        || !(0..FEATURES).all(|feature| call(function::PROBE_FEATURE, feature) == Ok(1))
    {
        return;
    }
    let pages = PAGES as usize;
    let memory = allocate_raw_pages(pages);
    if memory.is_null() {
        return;
    }
    let shared = SharedMemory(memory.cast());
    // What the guests run with, instead of our own.
    shared.set(AUTOSWAP_HSTATUS, super::csr::read_hstatus());
    shared.set(AUTOSWAP_FLAGS, FLAG_HSTATUS);
    // The host fills in the CSRs.
    if let Err(error) = call(function::SET_SHMEM, virt_to_phys(memory as usize) as usize) {
        crate::println!("[shv] No nested acceleration: {:?}", error);
        // SAFETY: the host refused these pages, which were allocated above.
        unsafe { free_raw_pages(memory, pages) };
        return;
    }
    MEMORY[cpu].store(memory as usize, Ordering::Relaxed);
    IS_IN_USE.store(true, Ordering::Relaxed);
    crate::println!("[shv] CPU {} uses SBI nested acceleration", cpu);
}

/// Hand over `hvip` if it changed. All else can wait for the next guest entry.
pub(super) fn sync_interrupts() {
    if let Some(shared) = current()
        && shared.is_dirty(number::HVIP)
    {
        call(function::SYNC_CSR, number::HVIP as usize).expect("the host takes a CSR");
    }
}

fn call(function: usize, argument: usize) -> Result<usize, SbiError> {
    sbi::sbi_call(Extension::Nacl, function, argument, 0)
}

/// The memory of the current hart, if it uses the extension.
#[inline]
pub(super) fn current() -> Option<SharedMemory> {
    if !IS_IN_USE.load(Ordering::Relaxed) {
        return None;
    }
    let memory = MEMORY[crate::arch::get_cpu().get_cpuid()].load(Ordering::Relaxed);
    (memory != 0).then_some(SharedMemory(memory as *mut u64))
}

impl SharedMemory {
    const WORDS: usize = PAGES as usize * CSRS_PER_PAGE;

    fn get(self, word: usize) -> u64 {
        assert!(word < Self::WORDS);
        // SAFETY: the word is within the memory, which is never freed.
        unsafe { core::ptr::read_volatile(self.0.add(word)) }
    }

    fn set(self, word: usize, value: u64) {
        assert!(word < Self::WORDS);
        // SAFETY: as above.
        unsafe { core::ptr::write_volatile(self.0.add(word), value) };
    }

    /// Read a CSR, as it was after the last exit of a guest if nothing wrote it
    /// since.
    pub fn read(self, csr: u32) -> u64 {
        self.get(CSRS_PER_PAGE + csr_index(csr))
    }

    /// Write a CSR. The host gets it with all others at the next guest entry, but
    /// not if it has that value already. Until then, the CSR reads as written, even
    /// if the hart does not support the value.
    pub fn write(self, csr: u32, value: u64) {
        let index = csr_index(csr);
        if self.get(CSRS_PER_PAGE + index) == value {
            return;
        }
        self.set(CSRS_PER_PAGE + index, value);
        let dirty = DIRTY + index / 64;
        self.set(dirty, self.get(dirty) | 1 << (index % 64));
    }

    fn is_dirty(self, csr: u32) -> bool {
        let index = csr_index(csr);
        self.get(DIRTY + index / 64) >> (index % 64) & 1 != 0
    }

    /// `hstatus` as guests run with it. The host exchanges it with our own, which
    /// thus never says that a guest runs, at each entry and exit.
    pub fn hstatus(self) -> u64 {
        self.get(AUTOSWAP_HSTATUS)
    }

    pub fn set_hstatus(self, value: u64) {
        self.set(AUTOSWAP_HSTATUS, value);
    }

    /// Have the host do an HFENCE.GVMA for everything before the next guest entry.
    pub fn fence_guest_memory(self) {
        self.add_fence(1 << 56);
    }

    /// Have the host do an HFENCE.VVMA for all of the VMID in `hgatp` before the
    /// next guest entry.
    pub fn fence_guest(self) {
        let vmid = self.read(number::HGATP) >> HGATP_VMID_SHIFT & HGATP_VMID_MASK;
        self.add_fence(5 << 56 | vmid << 16);
    }

    fn fence_word(entry: usize) -> usize {
        FENCES + entry * FENCE_WORDS
    }

    fn add_fence(self, config: u64) {
        let config = config | FENCE_PENDING;
        // The host takes all at once, so the pending ones come first.
        for entry in 0..MAX_FENCES {
            let old = self.get(Self::fence_word(entry));
            if old == config {
                return;
            }
            if old & FENCE_PENDING == 0 {
                self.set(Self::fence_word(entry), config);
                return;
            }
        }
        self.sync();
        self.set(Self::fence_word(0), config);
    }

    /// Hand over what the next guest entry would, for something else that depends
    /// on it.
    pub fn sync(self) {
        if (0..DIRTY_WORDS).any(|word| self.get(DIRTY + word) != 0) {
            call(function::SYNC_CSR, ALL).expect("the host takes CSRs");
        }
        if self.get(Self::fence_word(0)) & FENCE_PENDING != 0 {
            call(function::SYNC_HFENCE, ALL).expect("the host takes fences");
        }
    }

    /// Run `f`, which uses HLV, HLVX or HSV instructions, with the state and the
    /// privilege of the guest.
    pub fn with_guest_state<R>(self, f: impl FnOnce() -> R) -> R {
        self.sync();
        let own: u64;
        // SAFETY: without SPV, this changes only what those instructions do.
        unsafe {
            asm!("csrrw {0}, hstatus, {1}", out(reg) own, in(reg) self.hstatus() & !HSTATUS_SPV)
        };
        let result = f();
        // SAFETY: this is the value from above.
        unsafe { asm!("csrw hstatus, {0}", in(reg) own) };
        result
    }

    /// Leave the state of `guest` for the call that enters it.
    pub fn prepare_entry(self, guest: &GuestVcpu) {
        guest.csrs.load();
        for (index, register) in guest.iregs.reg.iter().enumerate().skip(1) {
            self.set(REGISTERS + index, *register as u64);
        }
    }
}

/// The function that enters the guest that the shared memory describes, at `sepc`.
/// It returns only if the host refuses.
pub(super) const ENTER_FUNCTION: usize = function::SYNC_SRET;

pub(super) extern "C" fn entry_failed(error: isize) -> ! {
    panic!(
        "SBI nested acceleration cannot enter a guest: {:?}",
        SbiError::from_error(error)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn changes_wait_until_the_host_takes_them() {
        let mut memory = alloc::vec![0u64; SharedMemory::WORDS];
        let shared = SharedMemory(memory.as_mut_ptr());
        let dirty = || (0..DIRTY_WORDS).map(|word| shared.get(DIRTY + word).count_ones());

        shared.write(number::HGATP, 0);
        assert_eq!(dirty().sum::<u32>(), 0);
        shared.write(number::HGATP, 9 << 60 | 5 << HGATP_VMID_SHIFT | 0x80000);
        shared.write(number::VSEPC, 0x1000);
        assert_eq!(shared.read(number::VSEPC), 0x1000);
        assert_eq!(dirty().sum::<u32>(), 2);
        assert_eq!(shared.get(DIRTY + 0x180 / 64), 1);

        // One entry for each different fence.
        for _ in 0..3 {
            shared.fence_guest();
            shared.fence_guest_memory();
        }
        let config = |entry| shared.get(SharedMemory::fence_word(entry));
        assert_eq!(config(0), FENCE_PENDING | 5 << 56 | 5 << 16);
        assert_eq!(config(1), FENCE_PENDING | 1 << 56);
        assert_eq!(config(2), 0);
    }
}
