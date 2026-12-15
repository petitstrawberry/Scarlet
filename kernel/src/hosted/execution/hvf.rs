//! userland-HVF (#710): guest EL0 code runs on Hypervisor.framework vCPUs,
//! while the kernel stays in this process.
//!
//! The VM maps the RAM arena at IPA = physical address, and shared objects in
//! an upper IPA window as they are first used. Each address space has a real
//! AArch64 stage-1 table (4K granule, ASID-tagged) that caches the extents the
//! hosted page metadata publishes, as the worker backend's mappings do. EL1 has
//! one page, mapped through TTBR1: each exception vector is `hvc #n`, so every
//! guest exception returns to the host, and a short stub flushes the TLB before
//! returning to EL0 after an entry was removed or narrowed.

use super::{
    Extent, GuestRun, Image, InterruptTarget, admission_cache, changed_extents,
    refresh_changed_extents, refresh_extents,
};
use crate::{
    arch::Trapframe,
    mem::page::ContiguousPages,
    sched::scheduler,
    task::Task,
    vm::vmem::{VirtualMemoryMap, VirtualMemoryPermission as Perm},
};
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use scarlet_hosted_runtime::{
    hvf::{self, Exit, Vcpu, reg, sys},
    run_gate::{MappingOutcome, RunGate, TaskId, WorkerId},
};
use std::{
    cell::RefCell,
    io,
    sync::{Mutex, OnceLock},
};

const PAGE: usize = 4096;
/// The granule of `hv_vm_map`: the host's page.
const CHUNK: u64 = 16384;
/// The EL1 page's address, in the upper half (TTBR1), away from all guest VAs.
const EL1_VA: u64 = 0xffff_ffff_ffe0_0000;
/// Where each vCPU's frame page is, one page per hosted CPU.
const FRAMES_VA: u64 = EL1_VA + 0x10_0000;
/// Where shared objects (above the RAM arena's physical range) are mapped.
const SHARED_IPA_BASE: u64 = 0x80_0000_0000;
const SHARED_IPA_END: u64 = 0x100_0000_0000;
/// PSTATE.SSBS.
const SSBS: u64 = 1 << 12;
/// The vector a synchronous exception from EL0 (AArch64) takes.
const LOWER_EL_SYNC: u64 = 8;

// The EL1 page: its code is copied there from here. On every exception from
// EL0 a vector saves the guest's whole register state into this vCPU's frame
// (SP_EL1 points at it) and returns to the host with hvc. To enter the guest,
// the host fills the frame and starts the restore routine at EL1, which
// flushes the TLB if the frame asks, loads the state and erets.
core::arch::global_asm!(
    ".p2align 12",
    ".globl _scarlet_hvf_el1_start",
    "_scarlet_hvf_el1_start:",
    // Sixteen vectors, 0x80 apart: save x0 and x1, note the vector, save the rest.
    ".irp vector, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15",
    "    .p2align 7",
    "    stp x0, x1, [sp]",
    "    mov x0, #\\vector",
    "    b Lhvf_save",
    ".endr",
    "Lhvf_save:",
    "    str x0, [sp, #296]",
    "    stp x2, x3, [sp, #16]",
    "    stp x4, x5, [sp, #32]",
    "    stp x6, x7, [sp, #48]",
    "    stp x8, x9, [sp, #64]",
    "    stp x10, x11, [sp, #80]",
    "    stp x12, x13, [sp, #96]",
    "    stp x14, x15, [sp, #112]",
    "    stp x16, x17, [sp, #128]",
    "    stp x18, x19, [sp, #144]",
    "    stp x20, x21, [sp, #160]",
    "    stp x22, x23, [sp, #176]",
    "    stp x24, x25, [sp, #192]",
    "    stp x26, x27, [sp, #208]",
    "    stp x28, x29, [sp, #224]",
    "    str x30, [sp, #240]",
    "    mrs x0, sp_el0",
    "    str x0, [sp, #248]",
    "    mrs x0, elr_el1",
    "    str x0, [sp, #256]",
    "    mrs x0, spsr_el1",
    "    str x0, [sp, #264]",
    "    mrs x0, esr_el1",
    "    str x0, [sp, #272]",
    "    mrs x0, far_el1",
    "    str x0, [sp, #280]",
    "    mrs x0, tpidr_el0",
    "    str x0, [sp, #288]",
    "    mrs x0, fpcr",
    "    str x0, [sp, #312]",
    "    mrs x0, fpsr",
    "    str x0, [sp, #320]",
    "    add x1, sp, #336",
    "    stp q0, q1, [x1, #0]",
    "    stp q2, q3, [x1, #32]",
    "    stp q4, q5, [x1, #64]",
    "    stp q6, q7, [x1, #96]",
    "    stp q8, q9, [x1, #128]",
    "    stp q10, q11, [x1, #160]",
    "    stp q12, q13, [x1, #192]",
    "    stp q14, q15, [x1, #224]",
    "    stp q16, q17, [x1, #256]",
    "    stp q18, q19, [x1, #288]",
    "    stp q20, q21, [x1, #320]",
    "    stp q22, q23, [x1, #352]",
    "    stp q24, q25, [x1, #384]",
    "    stp q26, q27, [x1, #416]",
    "    stp q28, q29, [x1, #448]",
    "    stp q30, q31, [x1, #480]",
    "    hvc #0",
    ".globl _scarlet_hvf_el1_restore",
    "_scarlet_hvf_el1_restore:",
    "    ldr x0, [sp, #304]",
    "    cbz x0, Lhvf_flushed",
    "    tbz x0, #0, Lhvf_tlb_done",
    "    tlbi vmalle1is",
    "Lhvf_tlb_done:",
    "    tbz x0, #1, Lhvf_icache_done",
    "    ic ialluis",
    "Lhvf_icache_done:",
    "    dsb ish",
    "    isb",
    "Lhvf_flushed:",
    "    add x1, sp, #336",
    "    ldp q0, q1, [x1, #0]",
    "    ldp q2, q3, [x1, #32]",
    "    ldp q4, q5, [x1, #64]",
    "    ldp q6, q7, [x1, #96]",
    "    ldp q8, q9, [x1, #128]",
    "    ldp q10, q11, [x1, #160]",
    "    ldp q12, q13, [x1, #192]",
    "    ldp q14, q15, [x1, #224]",
    "    ldp q16, q17, [x1, #256]",
    "    ldp q18, q19, [x1, #288]",
    "    ldp q20, q21, [x1, #320]",
    "    ldp q22, q23, [x1, #352]",
    "    ldp q24, q25, [x1, #384]",
    "    ldp q26, q27, [x1, #416]",
    "    ldp q28, q29, [x1, #448]",
    "    ldp q30, q31, [x1, #480]",
    "    ldr x0, [sp, #312]",
    "    msr fpcr, x0",
    "    ldr x0, [sp, #320]",
    "    msr fpsr, x0",
    "    ldr x0, [sp, #248]",
    "    msr sp_el0, x0",
    "    ldr x0, [sp, #256]",
    "    msr elr_el1, x0",
    "    ldr x0, [sp, #264]",
    "    msr spsr_el1, x0",
    "    ldr x0, [sp, #288]",
    "    msr tpidr_el0, x0",
    "    ldp x2, x3, [sp, #16]",
    "    ldp x4, x5, [sp, #32]",
    "    ldp x6, x7, [sp, #48]",
    "    ldp x8, x9, [sp, #64]",
    "    ldp x10, x11, [sp, #80]",
    "    ldp x12, x13, [sp, #96]",
    "    ldp x14, x15, [sp, #112]",
    "    ldp x16, x17, [sp, #128]",
    "    ldp x18, x19, [sp, #144]",
    "    ldp x20, x21, [sp, #160]",
    "    ldp x22, x23, [sp, #176]",
    "    ldp x24, x25, [sp, #192]",
    "    ldp x26, x27, [sp, #208]",
    "    ldp x28, x29, [sp, #224]",
    "    ldr x30, [sp, #240]",
    "    ldp x0, x1, [sp]",
    "    eret",
    ".globl _scarlet_hvf_el1_end",
    "_scarlet_hvf_el1_end:",
);

unsafe extern "C" {
    static scarlet_hvf_el1_start: u8;
    static scarlet_hvf_el1_restore: u8;
    static scarlet_hvf_el1_end: u8;
}

/// A vCPU's saved guest state, as the EL1 code lays it out.
#[repr(C)]
struct Frame {
    x: [u64; 31],
    sp: u64,
    elr: u64,
    spsr: u64,
    esr: u64,
    far: u64,
    tpidr: u64,
    vector: u64,
    flush: u64,
    fpcr: u64,
    fpsr: u64,
    _pad: u64,
    q: [u128; 32],
}

const _: () = {
    assert!(core::mem::offset_of!(Frame, sp) == 248);
    assert!(core::mem::offset_of!(Frame, vector) == 296);
    assert!(core::mem::offset_of!(Frame, flush) == 304);
    assert!(core::mem::offset_of!(Frame, fpcr) == 312);
    assert!(core::mem::offset_of!(Frame, q) == 336);
    assert!(size_of::<Frame>() <= PAGE);
};

/// Bumped whenever newly published guest code may be stale in instruction
/// caches: a vCPU behind it invalidates its instruction cache before running
/// guest code (the host wrote the code through its data cache).
static CODE: AtomicU64 = AtomicU64::new(1);
/// Frame flush bits for the restore routine.
const FLUSH_TLB: u64 = 1 << 0;
const FLUSH_ICACHE: u64 = 1 << 1;

/// Bumped whenever any stage-1 entry is removed or narrowed, or an ASID is
/// released: a vCPU that last flushed before must flush before running guest
/// code, unless another vCPU already flushed for it.
static SHOOTDOWN: AtomicU64 = AtomicU64::new(1);
/// The latest SHOOTDOWN and CODE values some vCPU flushed for. TLBs and
/// instruction caches belong to physical CPUs, which a vCPU's thread moves
/// between, so every flush is broadcast (`tlbi vmalle1is`, `ic ialluis`) and
/// one covers all vCPUs.
static TLB_FLUSHED: AtomicU64 = AtomicU64::new(1);
static CODE_FLUSHED: AtomicU64 = AtomicU64::new(1);

/// Hardware ASIDs. The guest's MMU has 8-bit ASIDs (ID_AA64MMFR0_EL1.ASIDBits
/// is 0 under Hypervisor.framework, so TCR_EL1.AS has no effect), fewer than
/// Scarlet's address spaces: each space that runs gets one of its own, and a
/// released one is reused only once a broadcast flush has removed its
/// entries from every TLB.
struct HwAsids {
    next: u16,
    free: Vec<u16>,
    /// Released ASIDs and the SHOOTDOWN value a flush must reach first.
    pending: Vec<(u16, u64)>,
}

const HW_ASID_LIMIT: u16 = 255;
static HW_ASIDS: Mutex<HwAsids> = Mutex::new(HwAsids {
    next: 1,
    free: Vec::new(),
    pending: Vec::new(),
});

fn allocate_hw_asid() -> io::Result<u16> {
    let mut asids = HW_ASIDS.lock().unwrap();
    let flushed = TLB_FLUSHED.load(Ordering::Acquire);
    let HwAsids { free, pending, .. } = &mut *asids;
    pending.retain(|&(asid, needed)| {
        let ready = needed <= flushed;
        if ready {
            free.push(asid);
        }
        !ready
    });
    if let Some(asid) = asids.free.pop() {
        return Ok(asid);
    }
    if asids.next <= HW_ASID_LIMIT {
        asids.next += 1;
        return Ok(asids.next - 1);
    }
    Err(io::Error::other(
        "Every Hypervisor.framework ASID is in use by a live address space",
    ))
}

fn release_hw_asid(asid: u16) {
    let needed = SHOOTDOWN.fetch_add(1, Ordering::AcqRel) + 1;
    HW_ASIDS.lock().unwrap().pending.push((asid, needed));
}
/// Each hosted CPU's vCPU identifier, for kicking it from other threads.
static VCPUS: [AtomicU64; crate::environment::MAX_NUM_CPUS] =
    [const { AtomicU64::new(u64::MAX) }; crate::environment::MAX_NUM_CPUS];

struct Machine {
    _el1: ContiguousPages,
    kernel: Mutex<Tables>,
    kernel_root: u64,
    /// The restore routine's address in the EL1 page.
    restore: u64,
    shared: Mutex<SharedWindows>,
    interrupts: Arc<InterruptTarget>,
}

// Only read after initialization, from any thread; the tables are not
// changed once built.
unsafe impl Sync for Machine {}
unsafe impl Send for Machine {}

#[derive(Default)]
struct SharedWindows {
    by_physical: BTreeMap<u64, u64>,
    next: u64,
}

static MACHINE: OnceLock<Machine> = OnceLock::new();

/// Create the VM and map the RAM arena into it. Call once, after the RAM
/// arena and the page allocator exist.
pub(in crate::hosted) fn initialize() -> Result<(), &'static str> {
    let bits = hvf::create_vm().map_err(|_| "Cannot create a Hypervisor.framework VM")?;
    if bits < 40 {
        return Err("Hypervisor.framework offers too small a guest physical space");
    }
    let (alias, base, len) =
        crate::hosted::memory::ram_alias().ok_or("Hosted RAM is not initialized")?;
    // SAFETY: the RAM arena is mapped for the life of the process.
    unsafe { hvf::map(alias.cast(), base, len) }.map_err(|_| "Cannot map RAM into the VM")?;

    let el1 = ContiguousPages::new_aligned(1, PAGE).ok_or("Cannot allocate the EL1 page")?;
    // SAFETY: the linker places the EL1 code between its start and end
    // symbols; the page is fresh and private.
    let restore = unsafe {
        let start = &raw const scarlet_hvf_el1_start;
        let len = (&raw const scarlet_hvf_el1_end).offset_from(start) as usize;
        if len > PAGE {
            return Err("The EL1 code does not fit its page");
        }
        let page = el1.as_ptr().cast::<u8>();
        core::ptr::write_bytes(page, 0, PAGE);
        core::ptr::copy_nonoverlapping(start, page, len);
        scarlet_hosted_runtime::synchronize_instructions(page.cast(), PAGE);
        EL1_VA + (&raw const scarlet_hvf_el1_restore).offset_from(start) as u64
    };
    let mut kernel = Tables::new().map_err(|_| "Cannot allocate the EL1 page table")?;
    // EL1 read and execute only; EL0 has no access.
    let descriptor = el1.as_paddr() | VALID_PAGE | ACCESS | INNER_SHAREABLE | UXN | AP_EL1_RO;
    kernel
        .set(EL1_VA, descriptor)
        .map_err(|_| "Cannot map the EL1 page")?;
    MACHINE
        .set(Machine {
            _el1: el1,
            kernel_root: kernel.root,
            kernel: Mutex::new(kernel),
            restore,
            shared: Mutex::new(SharedWindows {
                by_physical: BTreeMap::new(),
                next: SHARED_IPA_BASE,
            }),
            interrupts: Arc::new(InterruptTarget::Hvf),
        })
        .map_err(|_| "The VM is already initialized")
}

/// A shared object is going away: unmap the host memory the VM maps for it.
pub(in crate::hosted) fn forget_shared(base: u64, len: usize) {
    let Some(machine) = MACHINE.get() else {
        return;
    };
    let mut windows = machine.shared.lock().unwrap();
    let chunks: Vec<(u64, u64)> = windows
        .by_physical
        .range(base..base + len as u64)
        .map(|(&physical, &ipa)| (physical, ipa))
        .collect();
    for (physical, ipa) in chunks {
        let _ = hvf::unmap(ipa, CHUNK as usize);
        windows.by_physical.remove(&physical);
    }
}

/// The IPA at which the VM sees physical address `pa`, mapping a shared object's
/// memory into the VM on first use.
fn ipa_of(pa: u64) -> io::Result<u64> {
    let machine = MACHINE.get().ok_or_else(|| io::Error::other("No VM"))?;
    if crate::hosted::memory::ram_area().is_some_and(|ram| (ram.start..=ram.end).contains(&pa)) {
        return Ok(pa);
    }
    let chunk = pa & !(CHUNK - 1);
    let mut windows = machine.shared.lock().unwrap();
    if let Some(&ipa) = windows.by_physical.get(&chunk) {
        return Ok(ipa + (pa - chunk));
    }
    let alias = crate::hosted::memory::shared_alias(chunk, CHUNK as usize)
        .ok_or_else(|| io::Error::other(alloc::format!("No host memory at {pa:#x}")))?;
    let ipa = windows.next;
    if ipa + CHUNK > SHARED_IPA_END {
        return Err(io::Error::other("The VM's shared memory window is full"));
    }
    // SAFETY: the shared object stays mapped until forget_shared unmaps it.
    unsafe { hvf::map(alias.cast(), ipa, CHUNK as usize) }?;
    windows.next += CHUNK;
    windows.by_physical.insert(chunk, ipa);
    Ok(ipa + (pa - chunk))
}

// Stage-1 descriptor bits (4K granule).
const VALID_PAGE: u64 = 0b11;
const ACCESS: u64 = 1 << 10;
const INNER_SHAREABLE: u64 = 3 << 8;
const NOT_GLOBAL: u64 = 1 << 11;
const AP_EL0_RW: u64 = 1 << 6;
const AP_EL0_RO: u64 = 3 << 6;
const AP_EL1_RO: u64 = 2 << 6;
const AP_EL1_RW: u64 = 0;
const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;
const ADDRESS: u64 = 0x0000_ffff_ffff_f000;

/// A four-level stage-1 table in guest RAM.
struct Tables {
    root: u64,
    pages: Vec<ContiguousPages>,
}

impl Tables {
    fn new() -> io::Result<Self> {
        let mut tables = Self {
            root: 0,
            pages: Vec::new(),
        };
        tables.root = tables.allocate()?;
        Ok(tables)
    }

    fn allocate(&mut self) -> io::Result<u64> {
        let page = ContiguousPages::new_aligned(1, PAGE)
            .ok_or_else(|| io::Error::other("Out of memory for page tables"))?;
        // SAFETY: a fresh page this table owns.
        unsafe { core::ptr::write_bytes(page.as_ptr().cast::<u8>(), 0, PAGE) };
        let pa = page.as_paddr();
        self.pages.push(page);
        Ok(pa)
    }

    fn table(pa: u64) -> *mut u64 {
        crate::hosted::memory::alias_for(pa).expect("Page table in RAM") as *mut u64
    }

    /// The level-3 entry for `va`, making the tables on the way if `create`.
    fn entry(&mut self, va: u64, create: bool) -> io::Result<Option<*mut u64>> {
        let mut table = self.root;
        for level in 0..3 {
            let index = ((va >> (39 - 9 * level)) & 511) as usize;
            // SAFETY: `table` is one of this table's pages.
            let slot = unsafe { Self::table(table).add(index) };
            let descriptor = unsafe { slot.read_volatile() };
            table = if descriptor & 1 != 0 {
                descriptor & ADDRESS
            } else if create {
                let next = self.allocate()?;
                // Other vCPUs may walk the table meanwhile: the zeroed table
                // must be visible before the entry that links it.
                core::sync::atomic::fence(Ordering::Release);
                unsafe { slot.write_volatile(next | 0b11) };
                next
            } else {
                return Ok(None);
            };
        }
        // SAFETY: as above.
        Ok(Some(unsafe {
            Self::table(table).add(((va >> 12) & 511) as usize)
        }))
    }

    fn set(&mut self, va: u64, descriptor: u64) -> io::Result<()> {
        let slot = self.entry(va, true)?.expect("created");
        // The page's contents before the entry that maps it, as above.
        core::sync::atomic::fence(Ordering::Release);
        // SAFETY: an entry of this table.
        unsafe { slot.write_volatile(descriptor) };
        Ok(())
    }

    fn clear(&mut self, va: u64) -> io::Result<()> {
        if let Some(slot) = self.entry(va, false)? {
            // SAFETY: an entry of this table.
            unsafe { slot.write_volatile(0) };
        }
        Ok(())
    }
}

/// An address space's stage-1 table and what is installed in it.
pub(in crate::hosted) struct Space {
    tables: Tables,
    /// The hardware ASID tagging this space's TLB entries.
    asid: u16,
    /// What the table maps, by guest address.
    installed: BTreeMap<usize, Extent>,
    admission: admission_cache::Cache<VirtualMemoryMap, super::Extents>,
    gate: Arc<RunGate>,
    resync_code: bool,
}

// The tables' pages are only touched under the owning Image's lock.
unsafe impl Send for Space {}

impl Drop for Space {
    fn drop(&mut self) {
        release_hw_asid(self.asid);
    }
}

impl Space {
    fn new(scarlet_asid: u16) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let tables = Tables::new()?;
        Ok(Self {
            tables,
            asid: allocate_hw_asid()?,
            installed: BTreeMap::new(),
            admission: Default::default(),
            gate: Arc::new(RunGate::new(WorkerId {
                address_space: scarlet_asid as usize,
                image_generation: NEXT.fetch_add(1, Ordering::Relaxed),
            })),
            resync_code: false,
        })
    }

    /// Whether the tables already publish what the VM and its owners hold.
    fn is_current(&self, image: &Image) -> bool {
        !self.resync_code
            && self.admission.generation()
                == Some(image.publication_generation.load(Ordering::Acquire))
            && self.admission.owners_current(super::map_version)
    }

    fn ttbr0(&self) -> u64 {
        self.tables.root | u64::from(self.asid) << 48
    }

    /// Bring the stage-1 table up to date with the published extents. Other
    /// threads of this space are stopped first unless mappings are only added.
    fn publish(&mut self, image: &Image, task: &Task) -> io::Result<()> {
        let (mut retired, mut fresh) = (Vec::new(), Vec::new());
        let (removed, added) = if refresh_changed_extents(
            &mut self.admission,
            image,
            &task.vm_manager,
            &mut retired,
            &mut fresh,
        ) {
            // Only what changed: the extents that went and those that came,
            // less any that did both (a VMA split keeps its pages).
            let mut old: Vec<(usize, Extent)> = retired.into_iter().flatten().collect();
            let mut new: Vec<(usize, Extent)> = fresh.into_iter().flatten().collect();
            old.sort_by_key(|(address, _)| *address);
            new.sort_by_key(|(address, _)| *address);
            let removed: Vec<(usize, Extent)> = changed_extents(&old, &new).cloned().collect();
            let added: Vec<(usize, Extent)> = changed_extents(&new, &old).cloned().collect();
            (removed, added)
        } else {
            if !refresh_extents(&mut self.admission, image, &task.vm_manager) && !self.resync_code {
                return Ok(());
            }
            let desired: Vec<(usize, Extent)> = self
                .admission
                .values()
                .flat_map(|extents| {
                    extents
                        .iter()
                        .map(|(&address, extent)| (address, extent.clone()))
                })
                .collect();
            let installed: Vec<(usize, Extent)> = self
                .installed
                .iter()
                .map(|(address, extent)| (*address, extent.clone()))
                .collect();
            let removed: Vec<(usize, Extent)> =
                changed_extents(&installed, &desired).cloned().collect();
            let added: Vec<(usize, Extent)> =
                changed_extents(&desired, &installed).cloned().collect();
            (removed, added)
        };
        if removed.is_empty() && added.is_empty() && !self.resync_code {
            return Ok(());
        }
        // Entries that go or change may be in other vCPUs' TLBs: stop them.
        // An entry that was invalid cannot be, so additions need no stop.
        let parked = if removed.is_empty() && !self.resync_code {
            None
        } else {
            let barrier = self
                .gate
                .close_for_mapping()
                .map_err(|_| io::Error::other("Address space unavailable"))?;
            for permit in barrier.issued_permits() {
                kick_cpu(permit.vcpu);
            }
            Some(
                barrier
                    .wait()
                    .map_err(|_| io::Error::other("Address space retired"))?,
            )
        };
        for (address, extent) in &removed {
            for offset in (0..extent.len).step_by(PAGE) {
                self.tables.clear((address + offset) as u64)?;
            }
            if self.installed.get(address) == Some(extent) {
                self.installed.remove(address);
            }
        }
        for (address, extent) in &added {
            for offset in (0..extent.len).step_by(PAGE) {
                let pa = extent.pa + offset as u64;
                self.tables.set(
                    (address + offset) as u64,
                    user_descriptor(ipa_of(pa)?, extent.perms),
                )?;
            }
            self.installed.insert(*address, extent.clone());
        }
        // Code the host wrote must reach the guest's instruction fetch.
        let resync = core::mem::take(&mut self.resync_code);
        if resync
            || added
                .iter()
                .any(|(_, extent)| Perm::Execute.contained_in(extent.perms))
        {
            CODE.fetch_add(1, Ordering::AcqRel);
        }
        if !removed.is_empty() {
            SHOOTDOWN.fetch_add(1, Ordering::AcqRel);
        }
        if let Some(parked) = parked {
            parked
                .finish_after_mapping_ack(MappingOutcome::Committed)
                .map_err(|_| io::Error::other("Address space retired"))?;
        }
        Ok(())
    }
}

fn user_descriptor(ipa: u64, perms: usize) -> u64 {
    let mut descriptor = ipa | VALID_PAGE | ACCESS | INNER_SHAREABLE | NOT_GLOBAL | PXN;
    descriptor |= if Perm::Write.contained_in(perms) {
        AP_EL0_RW
    } else {
        AP_EL0_RO
    };
    if !Perm::Execute.contained_in(perms) {
        descriptor |= UXN;
    }
    descriptor
}

fn kick_cpu(cpu: usize) {
    if let Some(id) = VCPUS.get(cpu).map(|id| id.load(Ordering::Acquire)) {
        if id != u64::MAX {
            hvf::kick(id);
        }
    }
}

/// The host wrote guest code: every vCPU invalidates its instruction cache
/// before it next runs guest code.
pub(in crate::hosted) fn code_changed() {
    CODE.fetch_add(1, Ordering::AcqRel);
}

/// Stop the vCPU running `permit`'s Task.
pub(super) fn kick_permit(permit: scarlet_hosted_runtime::run_gate::RunPermit) {
    kick_cpu(permit.vcpu);
}

/// Stop every thread of `image`'s space before its mappings change.
pub(super) fn quiesce(image: &Image) {
    let space = image.hvf.read().unwrap();
    let Some(space) = space.as_ref() else {
        return;
    };
    if space.gate.try_parked() {
        return;
    }
    if let Ok(barrier) = space.gate.close_for_mapping() {
        for permit in barrier.issued_permits() {
            kick_cpu(permit.vcpu);
        }
        if let Ok(parked) = barrier.wait() {
            let _ = parked.finish_after_mapping_ack(MappingOutcome::Restored);
        }
    }
}

pub(super) fn try_parked(image: &Image) -> bool {
    image
        .hvf
        .try_read()
        .is_ok_and(|space| space.as_ref().is_none_or(|space| space.gate.try_parked()))
}

/// Code in `image` changed in place: refresh the guest's instruction view.
pub(super) fn invalidate_code(image: &Image) {
    if let Some(space) = image.hvf.write().unwrap().as_mut() {
        space.resync_code = true;
    }
}

struct Cpu {
    vcpu: Vcpu,
    /// The page the EL1 code saves the guest's state to and restores it from.
    frame: ContiguousPages,
    /// The SHOOTDOWN value this vCPU last flushed its TLB for.
    flushed: u64,
    /// The CODE value this vCPU last invalidated its instruction cache for.
    code: u64,
    /// The TTBR0_EL1 value last set, to skip setting it again.
    ttbr0: u64,
}

std::thread_local! {
    static CPU: RefCell<Option<Cpu>> = const { RefCell::new(None) };
}

fn configure(vcpu: &mut Vcpu, kernel_root: u64, frame: u64) -> io::Result<()> {
    // Normal write-back memory at index 0; Device-nGnRE at index 1.
    vcpu.set_sys_reg(sys::MAIR_EL1, 0x04ff)?;
    let tcr = 16 // T0SZ: 48-bit VAs
        | 1 << 8 | 1 << 10 | 3 << 12 // TTBR0 walks: WB, inner shareable; TG0 = 4K
        | 16 << 16 // T1SZ
        | 1 << 24 | 1 << 26 | 3 << 28 | 0b10 << 30 // TTBR1 walks; TG1 = 4K
        | 0b010 << 32 // IPS: 40 bits
        | 1 << 36; // 16-bit ASIDs
    vcpu.set_sys_reg(sys::TCR_EL1, tcr)?;
    vcpu.set_sys_reg(sys::TTBR1_EL1, kernel_root)?;
    vcpu.set_sys_reg(sys::VBAR_EL1, EL1_VA)?;
    vcpu.set_sys_reg(sys::SP_EL1, frame)?;
    // RES1 bits, MMU and caches on; EL0 may read CTR_EL0, use DC ZVA and IC,
    // and execute WFI/WFE (which then exit to the host as a yield).
    let sctlr =
        0x30d0_0800 | 1 | 1 << 2 | 1 << 12 | 1 << 14 | 1 << 15 | 1 << 16 | 1 << 18 | 1 << 26;
    vcpu.set_sys_reg(sys::SCTLR_EL1, sctlr)?;
    vcpu.set_sys_reg(sys::CPACR_EL1, 3 << 20)?; // FP/SIMD at EL0 and EL1
    vcpu.set_sys_reg(sys::CNTKCTL_EL1, 1 << 1)?; // EL0 reads CNTVCT_EL0
    // CNTVCT_EL0 is the host counter, which the vDSO converts as the kernel does.
    vcpu.set_vtimer_offset(0)?;
    Ok(())
}

fn with_cpu<R>(f: impl FnOnce(&mut Cpu) -> io::Result<R>) -> io::Result<R> {
    CPU.with(|cpu| {
        let mut cpu = cpu.borrow_mut();
        if cpu.is_none() {
            let machine = MACHINE.get().ok_or_else(|| io::Error::other("No VM"))?;
            let id = crate::arch::get_cpu().get_cpuid();
            let frame = ContiguousPages::new_aligned(1, PAGE)
                .ok_or_else(|| io::Error::other("Cannot allocate a vCPU frame"))?;
            let frame_va = FRAMES_VA + (id * PAGE) as u64;
            let descriptor =
                frame.as_paddr() | VALID_PAGE | ACCESS | INNER_SHAREABLE | AP_EL1_RW | UXN | PXN;
            machine.kernel.lock().unwrap().set(frame_va, descriptor)?;
            let mut vcpu = Vcpu::create()?;
            configure(&mut vcpu, machine.kernel_root, frame_va)?;
            VCPUS[id].store(vcpu.id(), Ordering::Release);
            *cpu = Some(Cpu {
                vcpu,
                frame,
                flushed: 0,
                code: 0,
                ttbr0: u64::MAX,
            });
        }
        f(cpu.as_mut().unwrap())
    })
}

/// Run `task`'s guest code on this hosted CPU's vCPU until it traps.
pub(super) fn run(image: &Arc<Image>, task: &Task, tf: &mut Trapframe) -> io::Result<GuestRun> {
    let (permit, gate, ttbr0, _irq) = {
        let vm = &task.vm_manager;
        // Shared: entries of other threads proceed together; a change to the
        // mappings (exclusive) waits for them, and stops the running ones.
        let _transaction = vm.mapping_transaction_shared();
        // The tables change only under the write lock; entering with nothing
        // to publish shares the read lock with the space's other threads.
        let current = image
            .hvf
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|space| space.is_current(image));
        if !current {
            let mut space = image.hvf.write().unwrap();
            if space.is_none() {
                *space = Some(Space::new(vm.get_asid())?);
            }
            space.as_mut().unwrap().publish(image, task)?;
        }
        let space = image.hvf.read().unwrap();
        let space = space.as_ref().unwrap();
        // A vCPU belongs to the Darwin thread that made it, and preemption
        // can resume this stack on another CPU's thread: hold it off from
        // choosing the CPU until the guest has stopped and the permit is
        // returned, so the permit names the CPU (and vCPU) that runs it.
        let irq = crate::sync::irq_guard::IrqGuard::new();
        let cpu = crate::arch::get_cpu().get_cpuid();
        let id = task.get_id();
        let generation = scheduler::get_task_pool()
            .task_generation(id)
            .expect("Running Task") as u64;
        let permit = space
            .gate
            .issue(TaskId { id, generation }, cpu)
            .map_err(|error| {
                io::Error::other(alloc::format!("Address space cannot admit Task: {error:?}"))
            })?;
        (permit, space.gate.clone(), space.ttbr0(), irq)
    };
    let target = MACHINE.get().expect("VM").interrupts.clone();
    super::super::interrupts::guest_entered(permit, Arc::downgrade(&target));
    let result = with_cpu(|cpu| cpu.enter(task, tf, ttbr0));
    super::super::interrupts::guest_stopped(permit);
    gate.acknowledge_stop(permit);
    drop(_irq);
    let run = result?;
    super::stop_profile::record(task, tf, matches!(run, GuestRun::Resume));
    Ok(run)
}

impl Cpu {
    fn frame(&mut self) -> &mut Frame {
        // SAFETY: this vCPU's own page, written by the guest only while the
        // vCPU runs on this thread.
        unsafe { &mut *self.frame.as_ptr().cast::<Frame>() }
    }

    fn enter(&mut self, task: &Task, tf: &mut Trapframe, ttbr0: u64) -> io::Result<GuestRun> {
        let restore = MACHINE.get().expect("VM").restore;
        let shootdown = SHOOTDOWN.load(Ordering::Acquire);
        let code = CODE.load(Ordering::Acquire);
        let flush = if shootdown != self.flushed && TLB_FLUSHED.load(Ordering::Acquire) < shootdown
        {
            FLUSH_TLB
        } else {
            0
        } | if code != self.code && CODE_FLUSHED.load(Ordering::Acquire) < code {
            FLUSH_ICACHE
        } else {
            0
        };
        {
            let frame = self.frame();
            for (slot, value) in frame.x.iter_mut().zip(tf.regs.reg.iter()) {
                *slot = *value as u64;
            }
            frame.sp = tf.sp;
            frame.elr = tf.elr;
            // NZCV, EL0t, and speculative store bypass allowed, as Linux runs
            // user code (SSBS clear serializes stores and later loads).
            frame.spsr = tf.spsr & 0xf000_0000 | SSBS;
            frame.tpidr = tf.tpidr_el0;
            frame.flush = flush;
            let state = task.vcpu.lock();
            for (slot, [low, high]) in frame.q.iter_mut().zip(state.fpu.v.iter()) {
                *slot = *low as u128 | (*high as u128) << 64;
            }
            frame.fpcr = state.fpu.fpcr;
            frame.fpsr = state.fpu.fpsr;
        }
        if self.ttbr0 != ttbr0 {
            self.vcpu.set_sys_reg(sys::TTBR0_EL1, ttbr0)?;
            self.ttbr0 = ttbr0;
        }
        self.vcpu.set_reg(reg::PC, restore);
        self.vcpu.set_reg(reg::CPSR, 0x3c5); // EL1h, interrupts masked
        let mut round = 0;
        loop {
            round += 1;
            let exit = self.vcpu.run().map_err(|error| {
                io::Error::other(alloc::format!(
                    "{error} (round {round}, pc {:#x}, cpsr {:#x}, sp_el1 frame {:#x})",
                    self.vcpu.reg(reg::PC),
                    self.vcpu.reg(reg::CPSR),
                    self.frame.as_paddr()
                ))
            })?;
            let pc = self.vcpu.reg(reg::PC);
            let at_el0 = self.vcpu.reg(reg::CPSR) & 0xf == 0;
            match exit {
                // The EL1 code saved the guest's state.
                Exit::Exception { syndrome, .. } if syndrome >> 26 == 0x16 => {
                    self.ran(shootdown, code, flush);
                    let frame = self.frame();
                    for (value, saved) in tf.regs.reg.iter_mut().zip(frame.x.iter()) {
                        *value = *saved as usize;
                    }
                    tf.sp = frame.sp;
                    tf.elr = frame.elr;
                    tf.spsr = frame.spsr & 0xf000_0000;
                    tf.esr_el1 = frame.esr;
                    tf.far_el1 = frame.far;
                    tf.tpidr_el0 = frame.tpidr;
                    let vector = frame.vector;
                    let (fpcr, fpsr) = (frame.fpcr, frame.fpsr);
                    let q = frame.q;
                    let mut state = task.vcpu.lock();
                    state.fpu_used = true;
                    for (slot, value) in state.fpu.v.iter_mut().zip(q.iter()) {
                        *slot = [*value as u64, (*value >> 64) as u64];
                    }
                    state.fpu.fpcr = fpcr;
                    state.fpu.fpsr = fpsr;
                    drop(state);
                    return if vector == LOWER_EL_SYNC {
                        Ok(GuestRun::Trap)
                    } else {
                        Err(io::Error::other(alloc::format!(
                            "unexpected EL1 vector {vector} (ESR_EL1 {:#x}) at {:#x}",
                            tf.esr_el1,
                            tf.elr
                        )))
                    };
                }
                Exit::Canceled if at_el0 => {
                    // Kicked while the guest ran: its state is in the vCPU.
                    self.ran(shootdown, code, flush);
                    self.read_live_state(task, tf);
                    return Ok(GuestRun::Resume);
                }
                Exit::Canceled if (restore..restore + 0x200).contains(&pc) => {
                    // Kicked before the guest ran: tf still describes it.
                    return Ok(GuestRun::Resume);
                }
                // Kicked while a vector saved the state: let it finish.
                Exit::Canceled if (EL1_VA..restore).contains(&pc) => continue,
                // WFI and WFE trap to the host: treat them as a yield.
                Exit::Exception { syndrome, .. } if syndrome >> 26 == 0x01 && at_el0 => {
                    self.ran(shootdown, code, flush);
                    self.read_live_state(task, tf);
                    tf.elr += 4;
                    return Ok(GuestRun::Resume);
                }
                other => {
                    return Err(io::Error::other(alloc::format!(
                        "unexpected vCPU exit {other:?} at {pc:#x}"
                    )));
                }
            }
        }
    }

    /// The guest ran, so the restore routine performed `flush`, for
    /// `shootdown` and `code`.
    fn ran(&mut self, shootdown: u64, code: u64, flush: u64) {
        if flush & FLUSH_TLB != 0 {
            TLB_FLUSHED.fetch_max(shootdown, Ordering::AcqRel);
        }
        if flush & FLUSH_ICACHE != 0 {
            CODE_FLUSHED.fetch_max(code, Ordering::AcqRel);
        }
        self.flushed = shootdown;
        self.code = code;
    }

    /// Read the guest's state from a vCPU stopped at EL0.
    fn read_live_state(&self, task: &Task, tf: &mut Trapframe) {
        let vcpu = &self.vcpu;
        for (index, value) in tf.regs.reg.iter_mut().enumerate() {
            *value = vcpu.reg(reg::X0 + index as u32) as usize;
        }
        tf.sp = vcpu.sys_reg(sys::SP_EL0);
        tf.tpidr_el0 = vcpu.sys_reg(sys::TPIDR_EL0);
        tf.elr = vcpu.reg(reg::PC);
        tf.spsr = vcpu.reg(reg::CPSR) & 0xf000_0000;
        let mut state = task.vcpu.lock();
        state.fpu_used = true;
        for (index, slot) in state.fpu.v.iter_mut().enumerate() {
            let value = vcpu.simd(index as u32);
            *slot = [value as u64, (value >> 64) as u64];
        }
        state.fpu.fpcr = vcpu.reg(reg::FPCR);
        state.fpu.fpsr = vcpu.reg(reg::FPSR);
    }
}
