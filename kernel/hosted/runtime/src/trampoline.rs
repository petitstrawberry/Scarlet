//! Trampolines: stubs near guest text that a patched guest instruction
//! branches to instead of trapping, for work that needs nothing from the
//! kernel and only the worker's own state.
//!
//! Each trampoline serves one site and returns to the instruction after it.
//! Today the only kind reads the guest's thread pointer, which Darwin's
//! TPIDR_EL0 cannot hold (Darwin keeps the CPU number there): the worker
//! mirrors the guest's thread pointer in a pthread slot of the thread that
//! runs it, which the trampoline reads through TPIDRRO_EL0.
//!
//! The trampolines live in [`ZONES`], fixed ranges just below the kernel's
//! hosted PIE and mmap bases, within a branch's reach of the text placed
//! after them. (Darwin reserves the range below 0x70_0000_0000, so the PIE
//! base sits above the first zone.) The
//! kernel keeps guest mappings out of the zones, so the guest can neither
//! map over, change nor unmap them, and they appear in no guest map. A zone
//! is reserved in the worker on first use and is written only while every
//! guest thread is parked for a mapping change. A site out of reach, or a
//! full zone, keeps its trap.
//!
//! Every trampoline has a site record, so a signal taken inside one resolves
//! to a guest state (see [`resolve`]): the guest never sees a trampoline's
//! address or the worker values it loads.

use std::{
    collections::BTreeMap,
    ffi::c_void,
    io, ptr,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicPtr, AtomicU64, Ordering},
    },
};

use crate::platform_vm::{reserve, synchronize_instructions};

/// The length of each zone: 256 Ki trampolines of four words.
pub const ZONE_LEN: usize = 4 << 20;
/// Where the zones start: below the hosted PIE base (the main executable,
/// at 0x70_0040_0000) and below the mmap base (libraries, mapped upward
/// from 0x7b_0000_0000).
pub const ZONES: [usize; 2] = [0x70_0000_0000, 0x7b_0000_0000 - ZONE_LEN];

/// Whether `start..=end` overlaps a zone, which no guest mapping may.
pub fn overlaps_zone(start: usize, end: usize) -> bool {
    ZONES
        .iter()
        .any(|&zone| start < zone + ZONE_LEN && end >= zone)
}

const WORDS: usize = 4;
const SIZE: usize = WORDS * 4;
const PER_ZONE: usize = ZONE_LEN / SIZE;
/// A B instruction's reach either way.
const REACH: i64 = 1 << 27;

/// What a trampoline does for its site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// `mrs xN, tpidr_el0`: load the guest's thread pointer into xN.
    ReadThreadPointer,
}

/// The guest instruction a trampoline stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Site {
    pub pc: u64,
    pub register: u8,
    pub kind: Kind,
}

impl Site {
    fn encode(self) -> u64 {
        let kind = match self.kind {
            Kind::ReadThreadPointer => 1,
        };
        self.pc | u64::from(self.register) << 48 | kind << 56
    }

    fn decode(record: u64) -> Option<Self> {
        let kind = match record >> 56 {
            1 => Kind::ReadThreadPointer,
            _ => return None,
        };
        Some(Self {
            pc: record & ((1 << 48) - 1),
            register: (record >> 48) as u8,
            kind,
        })
    }
}

/// A zone's site records, one per trampoline; written while guest threads
/// are parked, read by signal handlers.
static RECORDS: [AtomicPtr<AtomicU64>; 2] = [const { AtomicPtr::new(ptr::null_mut()) }; 2];

struct Zone {
    base: usize,
    used: usize,
    writable: bool,
    dirty: bool,
}

struct Allocator {
    zones: [Option<Zone>; 2],
    sites: BTreeMap<(u64, u8), u64>,
}

static ALLOCATOR: Mutex<Allocator> = Mutex::new(Allocator {
    zones: [None, None],
    sites: BTreeMap::new(),
});

/// The byte offset from the TSD base of the pthread slot mirroring the
/// guest thread pointer, if an LDR immediate can reach it.
fn slot_offset() -> Option<usize> {
    static OFFSET: OnceLock<Option<usize>> = OnceLock::new();
    *OFFSET.get_or_init(|| {
        let mut key: libc::pthread_key_t = 0;
        if unsafe { libc::pthread_key_create(&mut key, None) } != 0 {
            return None;
        }
        let offset = key as usize * 8;
        (offset <= 0xfff * 8).then_some(offset)
    })
}

/// This thread's slot mirroring the guest thread pointer, or null.
pub(crate) fn thread_slot() -> *mut u64 {
    let Some(offset) = slot_offset() else {
        return ptr::null_mut();
    };
    let base: usize;
    // SAFETY: Reading TPIDRRO_EL0 has no side effects; Darwin keeps this
    // thread's TSD array there.
    unsafe { core::arch::asm!("mrs {}, tpidrro_el0", out(reg) base, options(nomem, nostack)) };
    ptr::with_exposed_provenance_mut((base & !7) + offset)
}

/// The branch to put at `site` for `mrs x<register>, tpidr_el0`, or `None`
/// to keep the trap. Call only while guest threads are parked; [`seal`]
/// before they run again.
pub(crate) fn read_thread_pointer(site: usize, register: u8) -> Option<u32> {
    // The trampoline loads into the register itself: x18 is the worker's
    // virtual register and xzr cannot hold the address.
    if register == 18 || register == 31 {
        return None;
    }
    let offset = slot_offset()?;
    let site = site as u64;
    let mut allocator = ALLOCATOR.lock().ok()?;
    let target = match allocator.sites.get(&(site, register)) {
        Some(&target) => target,
        None => {
            let target = allocator.place(
                Site {
                    pc: site,
                    register,
                    kind: Kind::ReadThreadPointer,
                },
                |n, back| {
                    let n = u32::from(n);
                    [
                        0xd53b_d060 | n,
                        0x927d_f000 | n << 5 | n,
                        0xf940_0000 | (offset as u32 / 8) << 10 | n << 5 | n,
                        back,
                    ]
                },
            )?;
            allocator.sites.insert((site, register), target);
            target
        }
    };
    branch(site, target)
}

/// Make the trampolines written since the last seal executable.
pub(crate) fn seal() -> io::Result<()> {
    let Ok(mut allocator) = ALLOCATOR.lock() else {
        return Ok(());
    };
    for zone in allocator.zones.iter_mut().flatten() {
        if zone.dirty {
            let base: *mut c_void = ptr::with_exposed_provenance_mut(zone.base);
            // SAFETY: The zone's written prefix, reserved and readable.
            unsafe { synchronize_instructions(base, zone.used * SIZE) };
            zone.dirty = false;
        }
        if zone.writable {
            let base: *mut c_void = ptr::with_exposed_provenance_mut(zone.base);
            if unsafe { libc::mprotect(base, ZONE_LEN, libc::PROT_READ | libc::PROT_EXEC) } != 0 {
                return Err(io::Error::last_os_error());
            }
            zone.writable = false;
        }
    }
    Ok(())
}

/// The site whose trampoline holds `pc`, if `pc` is in one.
pub(crate) fn resolve(pc: u64) -> Option<Site> {
    let pc = pc as usize;
    let (index, &zone) = ZONES
        .iter()
        .enumerate()
        .find(|&(_, &zone)| pc >= zone && pc < zone + ZONE_LEN)?;
    let records = RECORDS[index].load(Ordering::Acquire);
    if records.is_null() {
        return None;
    }
    // SAFETY: A zone's records are PER_ZONE entries, never freed.
    let record = unsafe { &*records.add((pc - zone) / SIZE) };
    Site::decode(record.load(Ordering::Acquire))
}

fn branch(from: u64, to: u64) -> Option<u32> {
    let delta = to as i64 - from as i64;
    (delta > -REACH && delta < REACH).then_some(0x1400_0000 | ((delta >> 2) as u32 & 0x03ff_ffff))
}

impl Allocator {
    /// Write a trampoline for `site` in a zone within its reach; `words`
    /// builds it from the register and the branch back.
    fn place(&mut self, site: Site, words: impl FnOnce(u8, u32) -> [u32; WORDS]) -> Option<u64> {
        // Text follows its zone; any trampoline in the zone must be in reach.
        let index = ZONES.iter().position(|&zone| {
            site.pc >= (zone + ZONE_LEN) as u64 && site.pc - (zone as u64) < REACH as u64
        })?;
        let zone = match &mut self.zones[index] {
            Some(zone) => zone,
            slot => {
                let base = reserve(ZONES[index], ZONE_LEN).ok()? as usize;
                let records = Box::leak(
                    (0..PER_ZONE)
                        .map(|_| AtomicU64::new(0))
                        .collect::<Box<[_]>>(),
                );
                RECORDS[index].store(records.as_mut_ptr(), Ordering::Release);
                slot.insert(Zone {
                    base,
                    used: 0,
                    writable: true,
                    dirty: false,
                })
            }
        };
        if zone.used == PER_ZONE {
            return None;
        }
        let target = (zone.base + zone.used * SIZE) as u64;
        let back = branch(target + (SIZE - 4) as u64, site.pc + 4)?;
        if !zone.writable {
            let base: *mut c_void = ptr::with_exposed_provenance_mut(zone.base);
            if unsafe { libc::mprotect(base, ZONE_LEN, libc::PROT_READ | libc::PROT_WRITE) } != 0 {
                return None;
            }
            zone.writable = true;
        }
        let code = words(site.register, back);
        // SAFETY: The zone is reserved, writable, and no guest thread runs.
        unsafe {
            ptr::copy_nonoverlapping(
                code.as_ptr(),
                ptr::with_exposed_provenance_mut::<u32>(target as usize),
                WORDS,
            );
        }
        let records = RECORDS[index].load(Ordering::Acquire);
        // SAFETY: zone.used < PER_ZONE.
        unsafe { &*records.add(zone.used) }.store(site.encode(), Ordering::Release);
        zone.used += 1;
        zone.dirty = true;
        Some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip_and_branches_reach_both_ways() {
        let site = Site {
            pc: 0x7b_0012_3454,
            register: 7,
            kind: Kind::ReadThreadPointer,
        };
        assert_eq!(Site::decode(site.encode()), Some(site));
        assert_eq!(Site::decode(0), None);
        assert_eq!(branch(0x1000, 0x1004), Some(0x1400_0001));
        assert_eq!(branch(0x1004, 0x1000), Some(0x17ff_ffff));
        assert_eq!(branch(0, REACH as u64), None);
        assert!(overlaps_zone(ZONES[1], ZONES[1]));
        assert!(overlaps_zone(ZONES[1] - 0x4000, ZONES[1]));
        assert!(!overlaps_zone(
            ZONES[1] + ZONE_LEN,
            ZONES[1] + ZONE_LEN + 0x3fff
        ));
        assert!(!overlaps_zone(0x7b_0000_0000, 0x7b_0000_3fff));
    }
}
