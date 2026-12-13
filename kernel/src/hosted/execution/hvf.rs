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
    Extent, GuestRun, Image, InterruptTarget, admission_cache, changed_extents, refresh_extents,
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
/// The TLB-flushing return stub within the EL1 page.
const RESUME_STUB: u64 = EL1_VA + 0x800;
/// Where shared objects (above the RAM arena's physical range) are mapped.
const SHARED_IPA_BASE: u64 = 0x80_0000_0000;
const SHARED_IPA_END: u64 = 0x100_0000_0000;
/// PSTATE.SSBS.
const SSBS: u64 = 1 << 12;
/// The vector a synchronous exception from EL0 (AArch64) takes.
const LOWER_EL_SYNC: u64 = 8;

/// Bumped whenever any stage-1 entry is removed or narrowed, or an ASID is
/// reused: a vCPU that last flushed before must flush before running guest code.
static SHOOTDOWN: AtomicU64 = AtomicU64::new(1);
/// Each hosted CPU's vCPU identifier, for kicking it from other threads.
static VCPUS: [AtomicU64; crate::environment::MAX_NUM_CPUS] =
    [const { AtomicU64::new(u64::MAX) }; crate::environment::MAX_NUM_CPUS];

struct Machine {
    _el1: ContiguousPages,
    kernel: Tables,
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
    let words = el1.as_ptr().cast::<u32>();
    // SAFETY: a fresh, private page.
    unsafe {
        core::ptr::write_bytes(words.cast::<u8>(), 0, PAGE);
        for vector in 0..16u32 {
            words
                .add(vector as usize * 32)
                .write(0xd400_0002 | vector << 5); // hvc #vector
        }
        let stub = words.add(0x800 / 4);
        stub.write(0xd508_871f); // tlbi vmalle1
        stub.add(1).write(0xd503_3b9f); // dsb ish
        stub.add(2).write(0xd503_3fdf); // isb
        stub.add(3).write(0xd69f_03e0); // eret
        scarlet_hosted_runtime::synchronize_instructions(words.cast(), PAGE);
    }
    let mut kernel = Tables::new().map_err(|_| "Cannot allocate the EL1 page table")?;
    // EL1 read and execute only; EL0 has no access.
    let descriptor = el1.as_paddr() | VALID_PAGE | ACCESS | INNER_SHAREABLE | UXN | AP_EL1_RO;
    kernel
        .set(EL1_VA, descriptor)
        .map_err(|_| "Cannot map the EL1 page")?;
    MACHINE
        .set(Machine {
            _el1: el1,
            kernel,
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
    asid: u16,
    installed: Vec<(usize, Extent)>,
    admission: admission_cache::Cache<VirtualMemoryMap, Vec<(usize, Extent)>>,
    gate: Arc<RunGate>,
    resync_code: bool,
}

// The tables' pages are only touched under the owning Image's lock.
unsafe impl Send for Space {}

impl Space {
    fn new(asid: u16) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        // A reused ASID may still have another space's entries in some TLB.
        SHOOTDOWN.fetch_add(1, Ordering::AcqRel);
        Ok(Self {
            tables: Tables::new()?,
            asid,
            installed: Vec::new(),
            admission: Default::default(),
            gate: Arc::new(RunGate::new(WorkerId {
                address_space: asid as usize,
                image_generation: NEXT.fetch_add(1, Ordering::Relaxed),
            })),
            resync_code: false,
        })
    }

    fn ttbr0(&self) -> u64 {
        self.tables.root | u64::from(self.asid) << 48
    }

    /// Bring the stage-1 table up to date with the published extents, with
    /// every other thread of this space stopped.
    fn publish(&mut self, image: &Image, task: &Task) -> io::Result<()> {
        let changed = refresh_extents(&mut self.admission, image, &task.vm_manager);
        if !changed && !self.resync_code {
            return Ok(());
        }
        let desired: Vec<(usize, Extent)> = self
            .admission
            .values()
            .flat_map(|extents| extents.iter().cloned())
            .collect();
        if desired == self.installed && !self.resync_code {
            return Ok(());
        }
        let barrier = self
            .gate
            .close_for_mapping()
            .map_err(|_| io::Error::other("Address space unavailable"))?;
        for permit in barrier.issued_permits() {
            kick_cpu(permit.vcpu);
        }
        let parked = barrier
            .wait()
            .map_err(|_| io::Error::other("Address space retired"))?;
        let removed: Vec<(usize, Extent)> = changed_extents(&self.installed, &desired)
            .cloned()
            .collect();
        let added: Vec<(usize, Extent)> = changed_extents(&desired, &self.installed)
            .cloned()
            .collect();
        let narrowed = !removed.is_empty();
        for (address, extent) in &removed {
            for offset in (0..extent.len).step_by(PAGE) {
                self.tables.clear((address + offset) as u64)?;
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
        }
        // Code the host wrote must reach the guest's instruction fetch.
        let resync = core::mem::take(&mut self.resync_code);
        let code = if resync { &desired } else { &added };
        for (_, extent) in code
            .iter()
            .filter(|(_, e)| Perm::Execute.contained_in(e.perms))
        {
            for offset in (0..extent.len).step_by(PAGE) {
                if let Some(alias) = crate::hosted::memory::alias_for(extent.pa + offset as u64) {
                    // SAFETY: a resident page of guest memory.
                    unsafe {
                        scarlet_hosted_runtime::synchronize_instructions(alias as *const _, PAGE)
                    };
                }
            }
        }
        if narrowed {
            SHOOTDOWN.fetch_add(1, Ordering::AcqRel);
        }
        self.installed = desired;
        parked
            .finish_after_mapping_ack(MappingOutcome::Committed)
            .map_err(|_| io::Error::other("Address space retired"))?;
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

/// Stop the vCPU running `permit`'s Task.
pub(super) fn kick_permit(permit: scarlet_hosted_runtime::run_gate::RunPermit) {
    kick_cpu(permit.vcpu);
}

/// Stop every thread of `image`'s space before its mappings change.
pub(super) fn quiesce(image: &Image) {
    let space = image.hvf.lock().unwrap();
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
        .try_lock()
        .is_ok_and(|space| space.as_ref().is_none_or(|space| space.gate.try_parked()))
}

/// Code in `image` changed in place: refresh the guest's instruction view.
pub(super) fn invalidate_code(image: &Image) {
    if let Some(space) = image.hvf.lock().unwrap().as_mut() {
        space.resync_code = true;
    }
}

struct Cpu {
    vcpu: Vcpu,
    /// The SHOOTDOWN value this vCPU last flushed its TLB for.
    flushed: u64,
}

std::thread_local! {
    static CPU: RefCell<Option<Cpu>> = const { RefCell::new(None) };
}

fn configure(vcpu: &mut Vcpu, kernel_root: u64) -> io::Result<()> {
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
    // RES1 bits, MMU and caches on; EL0 may read CTR_EL0, use DC ZVA and IC,
    // and execute WFI/WFE (which then exit to the host as a yield).
    let sctlr =
        0x30d0_0800 | 1 | 1 << 2 | 1 << 12 | 1 << 14 | 1 << 15 | 1 << 16 | 1 << 18 | 1 << 26;
    vcpu.set_sys_reg(sys::SCTLR_EL1, sctlr)?;
    vcpu.set_sys_reg(sys::CPACR_EL1, 3 << 20)?; // FP/SIMD at EL0 and EL1
    vcpu.set_sys_reg(sys::CNTKCTL_EL1, 1 << 1)?; // EL0 reads CNTVCT_EL0
    Ok(())
}

fn with_cpu<R>(f: impl FnOnce(&mut Cpu) -> io::Result<R>) -> io::Result<R> {
    CPU.with(|cpu| {
        let mut cpu = cpu.borrow_mut();
        if cpu.is_none() {
            let machine = MACHINE.get().ok_or_else(|| io::Error::other("No VM"))?;
            let mut vcpu = Vcpu::create()?;
            configure(&mut vcpu, machine.kernel.root)?;
            let id = crate::arch::get_cpu().get_cpuid();
            VCPUS[id].store(vcpu.id(), Ordering::Release);
            *cpu = Some(Cpu { vcpu, flushed: 0 });
        }
        f(cpu.as_mut().unwrap())
    })
}

/// Run `task`'s guest code on this hosted CPU's vCPU until it traps.
pub(super) fn run(image: &Arc<Image>, task: &Task, tf: &mut Trapframe) -> io::Result<GuestRun> {
    let (permit, gate, ttbr0) = {
        let vm = &task.vm_manager;
        let _transaction = vm.mapping_transaction();
        let mut space = image.hvf.lock().unwrap();
        if space.is_none() {
            *space = Some(Space::new(vm.get_asid())?);
        }
        let space = space.as_mut().unwrap();
        space.publish(image, task)?;
        // Waiting for the locks above may have moved this stack to another
        // CPU: the permit names the CPU (and vCPU) that runs it.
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
        (permit, space.gate.clone(), space.ttbr0())
    };
    let target = MACHINE.get().expect("VM").interrupts.clone();
    super::super::interrupts::guest_entered(permit, Arc::downgrade(&target));
    let result = with_cpu(|cpu| cpu.enter(task, tf, ttbr0));
    super::super::interrupts::guest_stopped(permit);
    gate.acknowledge_stop(permit);
    let run = result?;
    super::stop_profile::record(task, tf, matches!(run, GuestRun::Resume));
    Ok(run)
}

impl Cpu {
    fn enter(&mut self, task: &Task, tf: &mut Trapframe, ttbr0: u64) -> io::Result<GuestRun> {
        let vcpu = &mut self.vcpu;
        for (index, value) in tf.regs.reg.iter().enumerate() {
            vcpu.set_reg(reg::X0 + index as u32, *value as u64);
        }
        vcpu.set_sys_reg(sys::SP_EL0, tf.sp)?;
        vcpu.set_sys_reg(sys::TPIDR_EL0, tf.tpidr_el0)?;
        vcpu.set_sys_reg(sys::TTBR0_EL1, ttbr0)?;
        {
            let state = task.vcpu.lock();
            for (index, [low, high]) in state.fpu.v.iter().enumerate() {
                vcpu.set_simd(index as u32, *low as u128 | (*high as u128) << 64);
            }
            vcpu.set_reg(reg::FPCR, state.fpu.fpcr);
            vcpu.set_reg(reg::FPSR, state.fpu.fpsr);
        }
        // NZCV, EL0t, and speculative store bypass allowed, as Linux runs
        // user code (SSBS clear serializes stores and later loads).
        let pstate = tf.spsr & 0xf000_0000 | SSBS;
        let shootdown = SHOOTDOWN.load(Ordering::Acquire);
        let flushing = shootdown != self.flushed;
        if flushing {
            vcpu.set_sys_reg(sys::ELR_EL1, tf.elr)?;
            vcpu.set_sys_reg(sys::SPSR_EL1, pstate)?;
            vcpu.set_reg(reg::PC, RESUME_STUB);
            vcpu.set_reg(reg::CPSR, 0x3c5); // EL1h, interrupts masked
        } else {
            vcpu.set_reg(reg::PC, tf.elr);
            vcpu.set_reg(reg::CPSR, pstate);
        }
        let exit = vcpu.run()?;

        for (index, value) in tf.regs.reg.iter_mut().enumerate() {
            *value = vcpu.reg(reg::X0 + index as u32) as usize;
        }
        tf.sp = vcpu.sys_reg(sys::SP_EL0);
        tf.tpidr_el0 = vcpu.sys_reg(sys::TPIDR_EL0);
        {
            let mut state = task.vcpu.lock();
            state.fpu_used = true;
            for (index, slot) in state.fpu.v.iter_mut().enumerate() {
                let value = vcpu.simd(index as u32);
                *slot = [value as u64, (value >> 64) as u64];
            }
            state.fpu.fpcr = vcpu.reg(reg::FPCR);
            state.fpu.fpsr = vcpu.reg(reg::FPSR);
        }
        let at_el0 = vcpu.reg(reg::CPSR) & 0xf == 0;
        let pc = vcpu.reg(reg::PC);
        // A kick can land after the guest took an exception into EL1 but
        // before the vector's hvc: the exception is complete, so take it.
        let vector = match exit {
            Exit::Exception { syndrome, .. } if syndrome >> 26 == 0x16 => Some(syndrome & 0xffff),
            Exit::Canceled if !at_el0 && (EL1_VA..RESUME_STUB).contains(&pc) => {
                Some((pc - EL1_VA) / 0x80)
            }
            _ => None,
        };
        if let Some(vector) = vector {
            self.flushed = shootdown;
            tf.elr = vcpu.sys_reg(sys::ELR_EL1);
            tf.spsr = vcpu.sys_reg(sys::SPSR_EL1) & 0xf000_0000;
            tf.esr_el1 = vcpu.sys_reg(sys::ESR_EL1);
            tf.far_el1 = vcpu.sys_reg(sys::FAR_EL1);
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
        match exit {
            Exit::Canceled => {
                if at_el0 {
                    // The guest ran, so any flush before it is done.
                    self.flushed = shootdown;
                    tf.elr = pc;
                    tf.spsr = vcpu.reg(reg::CPSR) & 0xf000_0000;
                } else if !(flushing && (RESUME_STUB..RESUME_STUB + 16).contains(&pc)) {
                    return Err(io::Error::other(alloc::format!(
                        "vCPU stopped at EL1 outside the flush stub, at {pc:#x}"
                    )));
                }
                // Stopped inside the flush stub: the guest has not run yet,
                // and tf still holds where it resumes.
                Ok(GuestRun::Resume)
            }
            // WFI and WFE trap to the host: treat them as a yield.
            Exit::Exception { syndrome, .. } if syndrome >> 26 == 0x01 && at_el0 => {
                self.flushed = shootdown;
                tf.elr = vcpu.reg(reg::PC) + 4;
                tf.spsr = vcpu.reg(reg::CPSR) & 0xf000_0000;
                Ok(GuestRun::Resume)
            }
            other => Err(io::Error::other(alloc::format!(
                "unexpected vCPU exit {other:?} at {:#x}",
                vcpu.reg(reg::PC)
            ))),
        }
    }
}
