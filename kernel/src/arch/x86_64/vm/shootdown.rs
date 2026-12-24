//! Invalidation of translations that other CPUs may have cached.
//!
//! The kernel always runs on its own page table. Loading a page table drops
//! all translations but the global ones, and only the kernel half is global.
//! So a CPU holds translations of a user address space only while it runs user
//! code there, and entering the kernel is itself the invalidation. An initiator
//! therefore interrupts the CPUs that run in the changed address space, and
//! waits until each has entered the kernel. Such a CPU is in user mode or on
//! the last, lock-free instructions before it, so it takes the interrupt, and
//! the wait is short even if the initiator holds locks.
//!
//! Kernel translations are different: any CPU may hold them, also one that
//! waits, with interrupts masked, for a lock of the initiator. An ordinary
//! interrupt would never reach that CPU. A non-maskable one does.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

use super::is_kernel_asid;
use crate::arch::x86_64::interrupt::{VECTOR_LEAVE_USER, with_interrupts_disabled};
use crate::arch::x86_64::registers::{CR4_PGE, read_cr4, write_cr3, write_cr4};
use crate::arch::x86_64::{apic, get_cpu};
use crate::environment::MAX_NUM_CPUS;
use crate::sync::cache_padded::CachePadded;

struct CpuTranslations {
    /// Address space whose user half this CPU may have translations of, or 0.
    user_asid: AtomicU32,
    /// Counts how often this CPU entered the kernel from user mode.
    kernel_entries: AtomicU64,
    /// Last value of `KERNEL_CHANGES` this CPU has acted upon.
    kernel_changes_seen: AtomicU64,
}

static CPUS: [CachePadded<CpuTranslations>; MAX_NUM_CPUS] = [const {
    CachePadded::new(CpuTranslations {
        user_asid: AtomicU32::new(0),
        kernel_entries: AtomicU64::new(0),
        kernel_changes_seen: AtomicU64::new(0),
    })
}; MAX_NUM_CPUS];

/// Counts the changes of kernel translations that need an invalidation.
static KERNEL_CHANGES: AtomicU64 = AtomicU64::new(0);
/// CPUs that use the kernel's page table, as a bit mask.
static KERNEL_TABLE_USERS: AtomicU32 = AtomicU32::new(0);
const _: () = assert!(MAX_NUM_CPUS <= 32);

/// Iterations after which an initiator reports a CPU that does not answer.
const REPORT_AFTER_SPINS: u32 = 1 << 28;

/// Drop every translation of this CPU, global ones too.
///
/// This may interrupt itself, in the non-maskable interrupt handler.
pub(super) fn flush_local() {
    let cr4 = read_cr4() | CR4_PGE;
    // SAFETY: changing PGE only invalidates translations.
    unsafe {
        write_cr4(cr4 & !CR4_PGE);
        write_cr4(cr4);
    }
}

/// Make this CPU a target of kernel invalidations.
///
/// Call it before loading the kernel's page table.
pub(super) fn join_kernel_table(cpu_id: usize) {
    KERNEL_TABLE_USERS.fetch_or(1 << cpu_id, Ordering::SeqCst);
    fence(Ordering::SeqCst);
}

/// Act upon every change of kernel translations made so far.
///
/// Runs in the non-maskable interrupt handler, so it may only touch atomics.
pub(in crate::arch::x86_64) fn service_kernel_flush(cpu_id: usize) {
    let seen = &CPUS[cpu_id].kernel_changes_seen;
    loop {
        let changes = KERNEL_CHANGES.load(Ordering::SeqCst);
        if seen.load(Ordering::SeqCst) >= changes {
            return;
        }
        flush_local();
        seen.fetch_max(changes, Ordering::SeqCst);
    }
}

/// Load the kernel's page table after a trap from user mode.
pub(in crate::arch::x86_64) fn leave_user_address_space(cpu_id: usize) {
    super::load_kernel_cr3();
    let cpu = &CPUS[cpu_id];
    cpu.kernel_entries.fetch_add(1, Ordering::SeqCst);
    cpu.user_asid.store(0, Ordering::SeqCst);
}

/// Load the page table of the user code this CPU is about to run.
///
/// # Safety
/// Interrupts must be masked until the return to user mode, and `cr3` must be
/// the root of `asid`, which must outlive the user code's run on this CPU.
pub(in crate::arch::x86_64) unsafe fn enter_user_address_space(
    cpu_id: usize,
    asid: u16,
    cr3: usize,
) {
    debug_assert!(asid != 0 && cr3 != 0);
    // An initiator that does not see this has changed the table before the
    // load below, which then sees the change: the store is ordered first.
    CPUS[cpu_id].user_asid.store(asid as u32, Ordering::SeqCst);
    fence(Ordering::SeqCst);
    // SAFETY: the root shares the kernel half; see the contract.
    unsafe { write_cr3(cr3) };
}

/// Wait until `done`, reporting through the emergency console if it takes
/// implausibly long. Giving up would leave a stale translation in use.
fn wait_for(cpu: usize, what: &str, mut done: impl FnMut() -> bool, mut again: impl FnMut()) {
    let mut spins = 0u32;
    while !done() {
        core::hint::spin_loop();
        spins += 1;
        if spins == REPORT_AFTER_SPINS {
            crate::emergency_println!("[tlb] CPU {} does not {}", cpu, what);
            again();
            spins = 0;
        }
    }
}

/// Make sure that no CPU uses a translation of `asid` that is no longer in its
/// page table. Returns when that is so.
pub(super) fn synchronize(asid: u16) {
    with_interrupts_disabled(|| {
        fence(Ordering::SeqCst);
        if is_kernel_asid(asid) {
            synchronize_kernel();
        } else {
            synchronize_user(asid);
        }
    });
}

fn synchronize_user(asid: u16) {
    // This CPU runs the kernel, so it has no translations of any user half.
    let this = get_cpu().cpu_id;
    let mut waiting = [None; MAX_NUM_CPUS];
    for (cpu_id, cpu) in CPUS.iter().enumerate() {
        let entries = cpu.kernel_entries.load(Ordering::SeqCst);
        if cpu_id != this && cpu.user_asid.load(Ordering::SeqCst) == asid as u32 {
            waiting[cpu_id] = Some(entries);
            assert!(apic::send_ipi(cpu_id, VECTOR_LEAVE_USER));
        }
    }
    for (cpu_id, entries) in waiting.into_iter().enumerate() {
        let Some(entries) = entries else { continue };
        let cpu = &CPUS[cpu_id];
        wait_for(
            cpu_id,
            "leave user mode",
            || {
                cpu.user_asid.load(Ordering::SeqCst) != asid as u32
                    || cpu.kernel_entries.load(Ordering::SeqCst) != entries
            },
            || {
                apic::send_ipi(cpu_id, VECTOR_LEAVE_USER);
            },
        );
    }
}

fn synchronize_kernel() {
    let this = get_cpu().cpu_id;
    let change = KERNEL_CHANGES.fetch_add(1, Ordering::SeqCst) + 1;
    service_kernel_flush(this);
    let others = KERNEL_TABLE_USERS.load(Ordering::SeqCst) & !(1 << this);
    let seen = |cpu_id: usize| CPUS[cpu_id].kernel_changes_seen.load(Ordering::SeqCst) >= change;
    let targets = || (0..MAX_NUM_CPUS).filter(move |cpu_id| others & 1 << cpu_id != 0);
    for cpu_id in targets() {
        if !seen(cpu_id) {
            assert!(apic::send_nmi(cpu_id));
        }
    }
    for cpu_id in targets() {
        wait_for(
            cpu_id,
            "invalidate kernel translations",
            || seen(cpu_id),
            || {
                apic::send_nmi(cpu_id);
            },
        );
    }
}
