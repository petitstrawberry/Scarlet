//! Hardware ASIDs for user address spaces.
//!
//! Scarlet numbers address spaces with 16-bit IDs, but the stage-1 regime
//! tags TLB entries with 8-bit ASIDs (TCR_EL1.AS is clear, and the CPUs this
//! kernel runs on may implement no more). Each address space therefore gets
//! a hardware ASID of its own here, so that its TLB entries survive traps and
//! context switches without aliasing another space's.
//!
//! The scheme is the one Linux uses on arm64: an address space keeps its
//! hardware ASID for as long as the allocator's generation does not change.
//! When the 8-bit space runs out, the generation advances, the ASIDs CPUs are
//! running keep their number, and every CPU invalidates its local TLB before
//! it next installs an address space.
//!
//! The hypervisor numbers its virtual machines the same way: VMIDs are 8 bits
//! too, with a [`HardwareIds`] of their own.
use core::sync::atomic::{AtomicU64, Ordering};

use crate::environment::MAX_NUM_CPUS;
use crate::sync::IrqSpinLock;

const BITS: u32 = 8;
const COUNT: usize = 1 << BITS;
const MASK: u64 = COUNT as u64 - 1;
/// The generation lives above the hardware ASID; the first is 1, so a
/// context of 0 never matches one.
const GENERATION_STEP: u64 = COUNT as u64;

/// Each address space's context, generation and hardware ASID together, by
/// its Scarlet ASID; 0 when it has none.
static CONTEXTS: [AtomicU64; 1 << 16] = [const { AtomicU64::new(0) }; 1 << 16];

static ASIDS: HardwareIds = HardwareIds::new();

/// One 8-bit hardware ID space that tags TLB entries.
///
/// A context is a generation and a hardware ID together. Its owner keeps it
/// in an `AtomicU64` that starts at 0, for none.
pub(crate) struct HardwareIds {
    generation: AtomicU64,
    /// The context each CPU last installed; 0 after a rollover until it
    /// installs one again.
    active: [AtomicU64; MAX_NUM_CPUS],
    allocator: IrqSpinLock<Allocator>,
}

struct Allocator {
    /// Hardware ASIDs taken in the current generation.
    used: [u64; COUNT / 64],
    /// Where the next search starts.
    cursor: usize,
    /// The context each CPU was running at the last rollover, kept for it.
    reserved: [u64; MAX_NUM_CPUS],
    /// CPUs that must invalidate their local TLB before installing a space.
    flush_pending: u64,
    /// Hardware ASIDs never given to a user space (0, and the kernel's).
    excluded: [u64; COUNT / 64],
}

impl Allocator {
    fn test(map: &[u64; COUNT / 64], asid: usize) -> bool {
        map[asid / 64] & (1 << (asid % 64)) != 0
    }

    fn set(map: &mut [u64; COUNT / 64], asid: usize) {
        map[asid / 64] |= 1 << (asid % 64);
    }

    fn take_free(&mut self) -> Option<usize> {
        for step in 0..COUNT {
            let asid = (self.cursor + step) % COUNT;
            if !Self::test(&self.used, asid) && !Self::test(&self.excluded, asid) {
                Self::set(&mut self.used, asid);
                self.cursor = asid + 1;
                return Some(asid);
            }
        }
        None
    }

    /// Start a generation: only the ASIDs CPUs are running stay taken, and
    /// every CPU invalidates its TLB before it installs an address space.
    fn roll_over(&mut self, ids: &HardwareIds) -> u64 {
        let generation =
            ids.generation.fetch_add(GENERATION_STEP, Ordering::AcqRel) + GENERATION_STEP;
        self.used = [0; COUNT / 64];
        for cpu in 0..MAX_NUM_CPUS {
            let mut context = ids.active[cpu].swap(0, Ordering::AcqRel);
            // A CPU that took no space since the last rollover still runs
            // the one reserved for it then.
            if context == 0 {
                context = self.reserved[cpu];
            }
            if context != 0 {
                Self::set(&mut self.used, (context & MASK) as usize);
            }
            self.reserved[cpu] = context;
        }
        self.flush_pending = if MAX_NUM_CPUS >= 64 {
            u64::MAX
        } else {
            (1 << MAX_NUM_CPUS) - 1
        };
        generation
    }

    /// A context of the current generation for a space whose context was
    /// `previous`, keeping its hardware ASID when it can.
    fn new_context(&mut self, ids: &HardwareIds, previous: u64) -> u64 {
        let mut generation = ids.generation.load(Ordering::Acquire);
        if previous != 0 {
            let asid = (previous & MASK) as usize;
            let renewed = generation | asid as u64;
            // A CPU that was running it at the rollover kept its number.
            let mut kept = false;
            for reserved in &mut self.reserved {
                if *reserved == previous {
                    *reserved = renewed;
                    kept = true;
                }
            }
            if kept {
                return renewed;
            }
            if !Self::test(&self.used, asid) && !Self::test(&self.excluded, asid) {
                Self::set(&mut self.used, asid);
                return renewed;
            }
        }
        let asid = match self.take_free() {
            Some(asid) => asid,
            None => {
                generation = self.roll_over(ids);
                self.take_free()
                    .expect("A new ASID generation has a free hardware ASID")
            }
        };
        generation | asid as u64
    }
}

impl HardwareIds {
    pub(crate) const fn new() -> Self {
        Self {
            generation: AtomicU64::new(GENERATION_STEP),
            active: [const { AtomicU64::new(0) }; MAX_NUM_CPUS],
            allocator: IrqSpinLock::new(Allocator {
                used: [0; COUNT / 64],
                cursor: 1,
                reserved: [0; MAX_NUM_CPUS],
                flush_pending: 0,
                excluded: [1, 0, 0, 0],
            }),
        }
    }

    /// The hardware ID of the owner of `context` as CPU `cpu` installs it.
    /// `flush_local` must invalidate every translation this ID space tags on
    /// the calling CPU; it runs first if a rollover asks.
    pub(crate) fn activate(&self, cpu: usize, context: &AtomicU64, flush_local: fn()) -> u16 {
        let generation = self.generation.load(Ordering::Relaxed);
        let current = context.load(Ordering::Relaxed);
        let active = self.active[cpu].load(Ordering::Relaxed);
        // A rollover clears `active`, so this fails and takes the lock
        // whenever the generation may have moved on under us.
        if current != 0
            && (current ^ generation) >> BITS == 0
            && active != 0
            && self.active[cpu]
                .compare_exchange(active, current, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            return (current & MASK) as u16;
        }
        let mut allocator = self.allocator.lock();
        let generation = self.generation.load(Ordering::Acquire);
        let mut current = context.load(Ordering::Relaxed);
        if current == 0 || (current ^ generation) >> BITS != 0 {
            current = allocator.new_context(self, current);
            context.store(current, Ordering::Relaxed);
        }
        if allocator.flush_pending & (1 << cpu) != 0 {
            allocator.flush_pending &= !(1 << cpu);
            flush_local();
        }
        self.active[cpu].store(current, Ordering::Release);
        (current & MASK) as u16
    }

    /// Give back the hardware ID of `context`, whose translations every CPU
    /// has already invalidated.
    fn release(&self, context: &AtomicU64) {
        let mut allocator = self.allocator.lock();
        let context = context.swap(0, Ordering::AcqRel);
        if context != 0 && (context ^ self.generation.load(Ordering::Acquire)) >> BITS == 0 {
            let id = (context & MASK) as usize;
            allocator.used[id / 64] &= !(1 << (id % 64));
        }
    }
}

/// Never give user spaces the hardware ASID `asid` (the kernel's own).
pub(super) fn exclude(asid: u16) {
    let asid = (asid as u64 & MASK) as usize;
    Allocator::set(&mut ASIDS.allocator.lock().excluded, asid);
}

fn flush_local_stage1() {
    // SAFETY: invalidates this CPU's stage-1 TLB entries; the barriers
    // complete it before the next translation regime is installed.
    unsafe {
        core::arch::asm!("tlbi vmalle1", "dsb nsh", "isb", options(nostack));
    }
}

/// The hardware ASID for Scarlet address space `space` as CPU `cpu`
/// installs it, invalidating that CPU's TLB first if a rollover asks.
pub(crate) fn activate(cpu: usize, space: u16) -> u16 {
    ASIDS.activate(cpu, &CONTEXTS[space as usize], flush_local_stage1)
}

/// Give back the hardware ASID of address space `space`, whose
/// translations every CPU has already invalidated.
pub(crate) fn release(space: u16) {
    ASIDS.release(&CONTEXTS[space as usize]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn rollover_keeps_running_ids_and_flushes_before_reuse() {
        static FLUSHES: AtomicU64 = AtomicU64::new(0);
        fn flush() {
            FLUSHES.fetch_add(1, Ordering::Relaxed);
        }
        static IDS: HardwareIds = HardwareIds::new();

        let running = AtomicU64::new(0);
        let running_id = IDS.activate(1, &running, flush);
        assert_ne!(running_id, 0);
        let first = AtomicU64::new(0);
        let first_id = IDS.activate(0, &first, flush);
        assert_eq!(IDS.activate(0, &first, flush), first_id);

        // Use up the rest of the 255 IDs; none may repeat or be 0.
        let mut seen = [false; COUNT];
        seen[running_id as usize] = true;
        seen[first_id as usize] = true;
        for _ in 0..COUNT - 3 {
            let id = IDS.activate(0, &AtomicU64::new(0), flush) as usize;
            assert!(id != 0 && !seen[id]);
            seen[id] = true;
        }
        assert_eq!(FLUSHES.load(Ordering::Relaxed), 0);

        // The next one starts a generation. CPU 1 still runs its ID, so it
        // is not handed out, and CPU 0 flushes before it reuses any.
        for _ in 0..COUNT - 3 {
            let id = IDS.activate(0, &AtomicU64::new(0), flush);
            assert_ne!(id, running_id);
        }
        assert_eq!(FLUSHES.load(Ordering::Relaxed), 1);
        assert_eq!(IDS.activate(1, &running, flush), running_id);
        assert_eq!(FLUSHES.load(Ordering::Relaxed), 2);
    }
}
