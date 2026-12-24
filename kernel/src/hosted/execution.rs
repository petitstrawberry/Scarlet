//! Native guest execution and trap dispatch for a scheduled Task.
mod admission_cache;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod boundary;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod data_access;
#[cfg(target_os = "macos")]
pub(super) mod hvf;
#[cfg(target_os = "ios")]
pub(super) mod in_process;
#[cfg(any(target_os = "macos", target_os = "scarlet"))]
mod publication;
#[cfg(target_os = "scarlet")]
pub(super) mod scarlet;
mod stop_profile;
#[cfg(target_os = "ios")]
pub(super) use in_process::InterruptTarget;

use crate::vm::vmem::{VirtualMemoryMap, VirtualMemoryPermission as Perm};
use crate::{
    arch::Trapframe,
    sched::scheduler,
    task::Task,
    vm::{manager::VirtualMemoryManager, vmem::MappingOrigin},
};
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::{
    fmt,
    ops::Range,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};
#[cfg(not(target_os = "ios"))]
use scarlet_hosted_runtime::run_gate::RunPermit;
#[cfg(not(target_os = "scarlet"))]
use scarlet_hosted_runtime::worker_context::{GuestStop, Registers};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use scarlet_hosted_runtime::{
    run_gate::{MappingOutcome, RunGate, TaskId, WorkerId},
    worker::{Worker, WorkerControl, WorkerProcess, WorkerThread, identity},
    worker_memory::Protection,
};
use std::sync::Mutex;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{io, os::fd::AsFd};

#[derive(Default)]
pub(crate) struct Image {
    publication_generation: AtomicU64,
    /// What the latest generations changed, for a backend that republishes
    /// only that.
    changes: crate::sync::IrqSpinLock<ChangeLog>,
    guest_page_size: AtomicUsize,
    code: Mutex<Vec<(MappingOrigin, Range<usize>)>>,
    file_code: Mutex<BTreeMap<MappingOrigin, Arc<[Range<usize>]>>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    session: Mutex<Option<Session>>,
    #[cfg(target_os = "macos")]
    /// Read to enter the guest, written to change the stage-1 tables.
    hvf: std::sync::RwLock<Option<hvf::Space>>,
    #[cfg(target_os = "scarlet")]
    /// Read to enter the guest, written to change its address space.
    host_space: std::sync::RwLock<Option<scarlet::Space>>,
    #[cfg(target_os = "ios")]
    local: Mutex<Option<Arc<in_process::LocalImage>>>,
}

impl fmt::Debug for Image {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HostedImage")
    }
}

#[cfg(not(target_os = "ios"))]
#[derive(Clone, PartialEq, Eq)]
struct Extent {
    origin: MappingOrigin,
    vm_start: usize,
    pa: u64,
    len: usize,
    perms: usize,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    republish: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    parts: Vec<boundary::Part>,
}

/// A map's published extents, by guest address.
type Extents = alloc::collections::BTreeMap<usize, Extent>;

impl admission_cache::Snapshot for crate::vm::vmem::VirtualMemoryMap {
    fn key(&self) -> usize {
        self.vmarea.start
    }

    fn overlaps(&self, start: usize, end: usize) -> bool {
        self.vmarea.start <= end && start <= self.vmarea.end
    }

    fn needs_owner_check(&self) -> bool {
        self.owner
            .as_ref()
            .is_some_and(|owner| !owner.has_fixed_publication())
    }

    fn same(&self, other: &Self) -> bool {
        self.vmarea.start == other.vmarea.start
            && self.vmarea.end == other.vmarea.end
            && self.pmarea.start == other.pmarea.start
            && self.pmarea.end == other.pmarea.end
            && self.vm_start == other.vm_start
            && self.mapping_origin == other.mapping_origin
            && self.permissions == other.permissions
            && self.maximum_permissions == other.maximum_permissions
            && self.is_shared == other.is_shared
            && self.memory_attribute == other.memory_attribute
            && match (&self.owner, &other.owner) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Session {
    interrupts: Arc<InterruptTarget>,
    worker: Worker,
    gate: Arc<RunGate>,
    id: WorkerId,
    // VMAs and each owner's resident spans arrive in ascending virtual address.
    installed: Vec<(usize, Extent)>,
    desired: Vec<(usize, Extent)>,
    admission: admission_cache::Cache<crate::vm::vmem::VirtualMemoryMap, Extents>,
}

/// Follows the Scarlet Task across vCPU migration. Exec selects a new endpoint
/// by image identity; dropping the Task closes its worker thread.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Default, Debug)]
pub(crate) struct TaskThread(Mutex<Option<(WorkerId, WorkerThread)>>);

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Running {
    permit: RunPermit,
    interrupts: Arc<InterruptTarget>,
}

/// Where an interrupt for a running guest goes.
#[cfg(not(target_os = "ios"))]
pub(super) enum InterruptTarget {
    /// A worker, valid for exactly one worker lifetime, even across an exec.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Worker {
        control: Arc<WorkerControl>,
        gate: Arc<RunGate>,
        process: Arc<WorkerProcess>,
    },
    /// The vCPU the permit names.
    #[cfg(target_os = "macos")]
    Hvf,
    /// A host guest space, whose slots are this kernel's CPUs.
    #[cfg(target_os = "scarlet")]
    HostSpace(Arc<scarlet_hosted_runtime::scarlet::GuestSpace>),
}

#[cfg(not(target_os = "ios"))]
impl InterruptTarget {
    pub(super) fn request(&self, permit: RunPermit) {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Worker {
                control,
                gate,
                process,
            } => {
                if control.interrupt(permit).is_err() {
                    process.terminate().expect("Cannot confirm worker death");
                    gate.confirm_worker_death();
                }
            }
            #[cfg(target_os = "macos")]
            Self::Hvf => hvf::kick_permit(permit),
            #[cfg(target_os = "scarlet")]
            Self::HostSpace(space) => scarlet::kick(space, permit.vcpu),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn worker(&self) -> (&Arc<RunGate>, &Arc<WorkerProcess>) {
        match self {
            Self::Worker { gate, process, .. } => (gate, process),
            #[cfg(target_os = "macos")]
            Self::Hvf => unreachable!("A worker session has a worker target"),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Running {
    fn receive(
        self,
        thread: &mut WorkerThread,
    ) -> io::Result<scarlet_hosted_runtime::worker::Stop> {
        match thread.receive_stop() {
            Ok(stop)
                if stop.identity == identity(self.permit)
                    && self.interrupts.worker().0.acknowledge_stop(self.permit) =>
            {
                Ok(stop)
            }
            reply => {
                let (gate, process) = self.interrupts.worker();
                process.terminate()?;
                gate.confirm_worker_death();
                Err(reply
                    .err()
                    .unwrap_or_else(|| io::Error::other("Invalid worker stop identity")))
            }
        }
    }
}

/// The range each recent publication generation changed: `None` where any
/// mapping may have.
#[derive(Default)]
struct ChangeLog {
    entries: alloc::collections::VecDeque<(u64, Option<(usize, usize)>)>,
}

impl ChangeLog {
    const LENGTH: usize = 64;
}

impl Image {
    /// Any mapping may have changed. The caller holds the VM's metadata lock.
    pub(crate) fn invalidate_publication(&self) {
        self.note_change(None);
    }

    /// Only maps overlapping `start..=end` changed. The caller holds the VM's
    /// metadata lock.
    pub(crate) fn invalidate_publication_range(&self, start: usize, end: usize) {
        self.note_change(Some((start, end)));
    }

    fn note_change(&self, range: Option<(usize, usize)>) {
        let mut log = self.changes.lock();
        let generation = self
            .publication_generation
            .fetch_update(Ordering::Release, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .expect("Hosted publication generation exhausted")
            + 1;
        if log.entries.len() == ChangeLog::LENGTH {
            log.entries.pop_front();
        }
        log.entries.push_back((generation, range));
    }

    /// The ranges changed after generation `since` up to `until`, or `None`
    /// when any of those changes is unknown or no longer recorded.
    #[cfg(any(target_os = "macos", target_os = "scarlet"))]
    fn changes_between(&self, since: u64, until: u64) -> Option<Vec<(usize, usize)>> {
        let log = self.changes.lock();
        let first = log.entries.front()?.0;
        if since + 1 < first {
            return None;
        }
        let mut ranges = Vec::new();
        for &(generation, range) in &log.entries {
            if generation > since && generation <= until {
                ranges.push(range?);
            }
        }
        Some(ranges)
    }

    pub(crate) fn set_guest_page_size(&self, size: usize) {
        self.guest_page_size.store(size, Ordering::Relaxed);
        self.invalidate_publication();
    }

    pub(crate) fn guest_page_size(&self) -> usize {
        match self.guest_page_size.load(Ordering::Relaxed) {
            0 => crate::vm::execution_page_size(),
            size => size,
        }
    }

    pub(crate) fn add_code(&self, origin: MappingOrigin, range: Range<usize>) {
        self.code.lock().unwrap().push((origin, range));
        self.invalidate_publication();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn append_instruction_ranges(
        &self,
        origin: MappingOrigin,
        vm_start: usize,
        fragment: Range<usize>,
        base: usize,
        output: &mut Vec<Range<usize>>,
    ) {
        let mut append = |start: usize, end: usize| {
            let lo = start.max(fragment.start);
            let hi = end.min(fragment.end);
            if lo < hi {
                output.push(lo - base..hi - base);
            }
        };
        for (_, range) in self
            .code
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| *id == origin)
        {
            append(range.start, range.end);
        }
        if let Some(file) = self.file_code.lock().unwrap().get(&origin) {
            for range in file.iter() {
                append(vm_start + range.start, vm_start + range.end);
            }
        }
    }

    pub(crate) fn fork_into(
        &self,
        child: &crate::vm::manager::VirtualMemoryManager,
    ) -> Result<(), &'static str> {
        let image = child.hosted_image();
        image.set_guest_page_size(self.guest_page_size());
        *image.code.lock().unwrap() = self.code.lock().unwrap().clone();
        *image.file_code.lock().unwrap() = self.file_code.lock().unwrap().clone();
        #[cfg(target_os = "ios")]
        self.fork_signed_into(child)?;
        Ok(())
    }

    pub(crate) fn retain_file_code(&self, map: &crate::vm::vmem::VirtualMemoryMap) {
        if let Some(ranges) = map.owner.as_ref().and_then(|o| o.instruction_ranges()) {
            self.file_code
                .lock()
                .unwrap()
                .entry(map.mapping_origin)
                .or_insert(ranges);
        }
    }

    /// A writer can change code and restore RX before any thread reenters.
    /// Force a fresh snapshot even when address, frame and final flags match.
    pub(crate) fn invalidate_code(&self, start: usize, end_inclusive: usize) {
        self.invalidate_publication();
        #[cfg(target_os = "ios")]
        let _ = (start, end_inclusive);
        #[cfg(target_os = "macos")]
        if super::execution_backend() == super::ExecutionBackend::Hvf {
            return hvf::invalidate_code(self);
        }
        #[cfg(target_os = "scarlet")]
        {
            let _ = (start, end_inclusive);
            scarlet::invalidate_code(self);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(session) = self.session.lock().unwrap().as_mut() {
            let first = session
                .installed
                .partition_point(|(base, extent)| base.saturating_add(extent.len - 1) < start);
            for (base, extent) in &mut session.installed[first..] {
                if *base > end_inclusive {
                    break;
                }
                if Perm::Execute.contained_in(extent.perms) {
                    extent.republish = true;
                }
            }
        }
    }

    /// The VM transaction excludes new admissions even for a nonblocking
    /// legacy translation. Never wait for a worker under an IRQ guard.
    #[cfg(not(target_os = "ios"))]
    pub(crate) fn try_parked(&self) -> bool {
        #[cfg(target_os = "macos")]
        if super::execution_backend() == super::ExecutionBackend::Hvf {
            return hvf::try_parked(self);
        }
        #[cfg(target_os = "scarlet")]
        return scarlet::try_parked(self);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.session.try_lock().is_ok_and(|session| {
            session
                .as_ref()
                .is_none_or(|session| session.gate.try_parked())
        })
    }

    /// Whether resolving a fault must first stop this image's running guest
    /// threads. Workers must: the host maps their pages. Hypervisor.framework
    /// guests need not: a fault only adds a page, or replaces one the guest
    /// cannot write (a COW source, a read-only file page) and therefore
    /// cannot change while it is copied, and the next publication stops the
    /// vCPUs that may still map the old one before it removes it. A fault
    /// that drops the source's owner, and with it possibly the old page,
    /// stops them itself before the page can be freed.
    pub(crate) fn faults_stop_guests(&self) -> bool {
        #[cfg(target_os = "macos")]
        if super::execution_backend() == super::ExecutionBackend::Hvf {
            return false;
        }
        // A guest space keeps the host's own page tables: the same holds.
        !cfg!(target_os = "scarlet")
    }

    /// The caller owns the VM transaction, so new guest entries cannot race
    /// this snapshot. An acknowledgement never needs that transaction.
    #[cfg(not(target_os = "ios"))]
    pub(crate) fn quiesce(&self) {
        #[cfg(target_os = "macos")]
        if super::execution_backend() == super::ExecutionBackend::Hvf {
            return hvf::quiesce(self);
        }
        #[cfg(target_os = "scarlet")]
        scarlet::quiesce(self);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(session) = self.session.lock().unwrap().as_mut() {
            let gate = session.gate.clone();
            // The caller owns the mapping transaction. Once all permits have
            // stopped, another thread cannot enter while it changes the VM.
            if gate.try_parked() {
                return;
            }
            if let Ok(barrier) = gate.close_for_mapping() {
                for &permit in barrier.issued_permits() {
                    if session.worker.interrupt(permit).is_err() {
                        session.retire();
                        return;
                    }
                }
                if let Ok(parked) = barrier.wait() {
                    // New entries still need the VM transaction and must
                    // install changed mappings before issuing another permit.
                    let _ = parked.finish_after_mapping_ack(MappingOutcome::Restored);
                }
            }
        }
    }

    /// Run the Task's guest code until it traps, through the instance's
    /// execution backend.
    fn run(
        self: &Arc<Self>,
        vm: &VirtualMemoryManager,
        task: &Task,
        tf: &mut Trapframe,
    ) -> std::io::Result<GuestRun> {
        match super::execution_backend() {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            super::ExecutionBackend::Workers => self.run_in_worker(vm, task, tf),
            #[cfg(target_os = "macos")]
            super::ExecutionBackend::Hvf => hvf::run(self, vm, task, tf),
            #[cfg(target_os = "scarlet")]
            super::ExecutionBackend::HostSpace => scarlet::run(self, vm, task, tf),
            #[cfg(target_os = "ios")]
            super::ExecutionBackend::InProcess => {
                let _ = vm;
                self.run_in_process(task, tf)
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn run_in_worker(
        self: &Arc<Self>,
        vm: &VirtualMemoryManager,
        task: &Task,
        tf: &mut Trapframe,
    ) -> io::Result<GuestRun> {
        let mut endpoint = task.hosted_thread.0.lock().unwrap().take();
        let running = {
            let _transaction = vm.mapping_transaction();
            let mut session = self.session.lock().unwrap();
            if session.is_none() {
                static NEXT: AtomicU64 = AtomicU64::new(1);
                let id = WorkerId {
                    address_space: vm.get_asid() as usize,
                    image_generation: NEXT.fetch_add(1, Ordering::Relaxed),
                };
                let worker = Worker::start()?;
                let gate = Arc::new(RunGate::new(id));
                *session = Some(Session {
                    interrupts: Arc::new(InterruptTarget::Worker {
                        control: worker.control(),
                        process: worker.process(),
                        gate: gate.clone(),
                    }),
                    id,
                    worker,
                    gate,
                    installed: Vec::new(),
                    desired: Vec::new(),
                    admission: Default::default(),
                });
            }
            let session = session.as_mut().unwrap();
            session
                .admit(self, vm, task, tf, &mut endpoint)
                .inspect_err(|_| session.retire())?
        };
        let permit = running.permit;
        super::interrupts::guest_entered(permit, Arc::downgrade(&running.interrupts));
        let stop = running.receive(&mut endpoint.as_mut().unwrap().1);
        super::interrupts::guest_stopped(permit);
        let stop = stop?;
        *task.hosted_thread.0.lock().unwrap() = endpoint;
        let guest = stop.guest;
        store_stop(task, tf, &guest);
        if !guest.interrupted && tf.esr_el1 >> 26 == 0x24 {
            let address = data_access::data_address(tf.far_el1);
            let tx = vm.mapping_transaction();
            let boundary = self
                .session
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|session| {
                    let end = session.installed.partition_point(|(va, _)| *va <= address);
                    session.installed[..end]
                        .last()
                        .is_some_and(|(base, extent)| {
                            address - *base < extent.len && !extent.parts.is_empty()
                        })
                });
            if boundary {
                let required = if tf.esr_el1 & (1 << 6) != 0 {
                    Perm::Write
                } else {
                    Perm::Read
                };
                if vm.search_memory_map(address).is_some_and(|m| {
                    Perm::User.contained_in(m.permissions) && required.contained_in(m.permissions)
                }) {
                    match data_access::complete(
                        task,
                        tf,
                        &tx,
                        stop.exclusive.as_ref(),
                        stop.fault_instruction,
                    ) {
                        data_access::Result::Done => return Ok(GuestRun::Resume),
                        data_access::Result::Fault(denied) => tf.far_el1 = denied as u64,
                        data_access::Result::Unsupported(word) => {
                            return Err(io::Error::other(alloc::format!(
                                "Unsupported AArch64 boundary access {word:#010x} at {:#x} to {address:#x}",
                                tf.elr
                            )));
                        }
                    }
                }
            }
        }
        Ok(GuestRun::from_stop(&guest))
    }
}

/// Scan two address-ordered snapshots, advancing each cursor at most once.
#[cfg(not(target_os = "ios"))]
fn changed_extents<'a>(
    snapshot: &'a [(usize, Extent)],
    mut previous: &'a [(usize, Extent)],
) -> impl Iterator<Item = &'a (usize, Extent)> {
    snapshot.iter().filter(move |entry| {
        while let Some((first, rest)) = previous.split_first() {
            if first.0 >= entry.0 {
                break;
            }
            previous = rest;
        }
        previous.first() != Some(*entry)
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Session {
    fn retire(&mut self) {
        self.worker
            .terminate()
            .expect("Cannot confirm worker death");
        self.gate.confirm_worker_death();
    }

    fn admit(
        &mut self,
        image: &Image,
        vm: &VirtualMemoryManager,
        task: &Task,
        tf: &Trapframe,
        endpoint: &mut Option<(WorkerId, WorkerThread)>,
    ) -> io::Result<Running> {
        let cpu = crate::arch::get_cpu().get_cpuid();
        let page = crate::vm::execution_page_size();
        let desired = &mut self.desired;
        let changed = refresh_extents(&mut self.admission, image, vm);
        if changed {
            desired.clear();
            for extents in self.admission.values() {
                for (address, extent) in extents {
                    boundary::insert(desired, page, *address, extent.clone());
                }
            }
        }
        if changed && *desired != self.installed {
            let barrier = self
                .gate
                .close_for_mapping()
                .map_err(|_| io::Error::other("Worker unavailable"))?;
            for &permit in barrier.issued_permits() {
                self.worker.interrupt(permit)?;
            }
            let parked = barrier
                .wait()
                .map_err(|_| io::Error::other("Worker terminated"))?;
            for &(address, _) in changed_extents(&self.installed, desired) {
                self.worker.unmap(address)?;
            }
            for &(address, ref extent) in changed_extents(desired, &self.installed) {
                if !extent.parts.is_empty() {
                    boundary::publish(&mut self.worker, image, address, extent)?;
                    continue;
                }
                let (file, offset) = super::memory::worker_backing(extent.pa, extent.len)?;
                let mut ranges = Vec::new();
                let protection = if Perm::Execute.contained_in(extent.perms) {
                    if Perm::Write.contained_in(extent.perms) {
                        return Err(io::Error::other("Writable executable mapping"));
                    }
                    image.append_instruction_ranges(
                        extent.origin,
                        extent.vm_start,
                        address..address + extent.len,
                        address,
                        &mut ranges,
                    );
                    if ranges.is_empty() {
                        // ELF section tables are optional at run time. Preserve original
                        // data bytes and translate only words the guest actually fetches.
                        ranges.push(0..extent.len);
                        Protection::ReadExecuteOnFetch(&ranges)
                    } else {
                        ranges.sort_by_key(|range| range.start);
                        Protection::ReadExecute(&ranges)
                    }
                } else if Perm::Write.contained_in(extent.perms) {
                    Protection::ReadWrite
                } else {
                    Protection::ReadOnly
                };
                self.worker
                    .map(address, extent.len, file.as_fd(), offset, protection)
                    .map_err(|e| {
                        io::Error::other(alloc::format!(
                            "map {address:#x}, length {:#x}, origin base {:#x}, permissions {:#x}, offset {offset:#x}: {e}",
                            extent.len, extent.vm_start, extent.perms
                        ))
                    })?;
            }
            core::mem::swap(&mut self.installed, desired);
            parked
                .finish_after_mapping_ack(MappingOutcome::Committed)
                .unwrap();
        }
        let id = task.get_id();
        let generation = scheduler::get_task_pool()
            .task_generation(id)
            .expect("Running Task") as u64;
        let regs = load_registers(task, tf);
        let task_id = TaskId { id, generation };
        if endpoint.as_ref().is_none_or(|(id, _)| *id != self.id) {
            *endpoint = Some((self.id, self.worker.open_thread(task_id)?));
        }
        let permit = self
            .gate
            .issue(task_id, cpu)
            .map_err(|_| io::Error::other("Worker cannot admit Task"))?;
        endpoint
            .as_mut()
            .unwrap()
            .1
            .issue(permit, &regs, tf.tpidr_el0)?;
        Ok(Running {
            permit,
            interrupts: self.interrupts.clone(),
        })
    }
}

/// Refresh `admission` with the user-visible, resident extents of `vm`, the
/// mappings any backend publishes to the guest. Returns whether they may have
/// changed since the last refresh.
#[cfg(not(target_os = "ios"))]
fn refresh_extents(
    admission: &mut admission_cache::Cache<crate::vm::vmem::VirtualMemoryMap, Extents>,
    image: &Image,
    vm: &crate::vm::manager::VirtualMemoryManager,
) -> bool {
    admission.update(
        image.publication_generation.load(Ordering::Acquire),
        || vm.memmaps_iter_with(|maps| maps.filter(|m| published(m)).cloned().collect()),
        map_version,
        |m| map_extents(image, m),
        |m, since, extents| refresh_map_extents(image, m, since, extents),
    )
}

/// Bring `admission` up to date by what changed since its generation, when
/// that is known: `retired` gets the extents that went or changed and
/// `fresh` those that came or changed. Returns false when only a full
/// [`refresh_extents`] can.
#[cfg(any(target_os = "macos", target_os = "scarlet"))]
fn refresh_changed_extents(
    admission: &mut admission_cache::Cache<crate::vm::vmem::VirtualMemoryMap, Extents>,
    image: &Image,
    vm: &crate::vm::manager::VirtualMemoryManager,
    retired: &mut Vec<Extents>,
    fresh: &mut Vec<Extents>,
) -> bool {
    let now = image.publication_generation.load(Ordering::Acquire);
    let Some(since) = admission.generation() else {
        return false;
    };
    let Some(ranges) = image.changes_between(since, now) else {
        return false;
    };
    admission.update_ranges(
        now,
        &ranges,
        |start, end| {
            let mut maps = vm.memmaps_overlapping(start, end);
            maps.retain(published);
            maps
        },
        map_version,
        |m| map_extents(image, m),
        |m, since, extents| refresh_map_extents(image, m, since, extents),
        retired,
        fresh,
    )
}

/// Whether a backend publishes `m` to the guest at all.
#[cfg(not(target_os = "ios"))]
fn published(m: &VirtualMemoryMap) -> bool {
    Perm::User.contained_in(m.permissions) && m.permissions & 7 != 0
}

#[cfg(not(target_os = "ios"))]
fn map_version(m: &VirtualMemoryMap) -> Option<u64> {
    match &m.owner {
        Some(owner) => owner.publication_generation(),
        None => Some(0),
    }
}

/// The resident extents of `m` a backend publishes.
#[cfg(not(target_os = "ios"))]
fn map_extents(image: &Image, m: &VirtualMemoryMap) -> Extents {
    let mut extents = Extents::new();
    image.retain_file_code(m);
    visit_resident_extents(m, |address, pa, len, perms| {
        extents.insert(
            address,
            Extent {
                origin: m.mapping_origin,
                vm_start: m.vm_start,
                pa,
                len,
                perms,
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                parts: Vec::new(),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                republish: false,
            },
        );
    });
    extents
}

/// Bring `extents`, built for `m` when its owner was at version `since`, up
/// to date by rebuilding only the pages the owner changed since. Returns the
/// extents taken out and those put in, or `None` when the owner cannot say
/// what changed.
#[cfg(not(target_os = "ios"))]
fn refresh_map_extents(
    image: &Image,
    m: &VirtualMemoryMap,
    since: u64,
    extents: &mut Extents,
) -> Option<(Extents, Extents)> {
    use crate::environment::PAGE_SIZE;
    let changes = m.owner.as_ref()?.publication_changes_since(since)?;
    let first_page = (m.vmarea.start - m.vm_start) / PAGE_SIZE;
    let end_page = first_page + m.vmarea.size() / PAGE_SIZE;
    let (mut out, mut into) = (Extents::new(), Extents::new());
    for (first, count) in changes {
        let (low, high) = (
            first.max(first_page),
            first.saturating_add(count).min(end_page),
        );
        if low >= high {
            continue;
        }
        let mut start = m.vm_start + low * PAGE_SIZE;
        let mut end = m.vm_start + high * PAGE_SIZE - 1;
        // Extents reaching across either end are rebuilt whole.
        if let Some((&address, extent)) = extents.range(..start).next_back()
            && address + extent.len > start
        {
            start = address;
        }
        if let Some((&address, extent)) = extents.range(..=end).next_back()
            && address + extent.len - 1 > end
        {
            end = address + extent.len - 1;
        }
        let gone: Vec<usize> = extents
            .range(start..=end)
            .map(|(&address, _)| address)
            .collect();
        for address in gone {
            let extent = extents.remove(&address).unwrap();
            // One an earlier change put in was never published.
            if into.get(&address) == Some(&extent) {
                into.remove(&address);
            } else {
                out.entry(address).or_insert(extent);
            }
        }
        let mut part = m.clone();
        part.vmarea = crate::vm::vmem::MemoryArea::new(start, end);
        for (address, extent) in map_extents(image, &part) {
            into.insert(address, extent.clone());
            extents.insert(address, extent);
        }
    }
    // What was put back as it was did not change.
    let same: Vec<usize> = out
        .iter()
        .filter(|(address, extent)| into.get(address) == Some(*extent))
        .map(|(&address, _)| address)
        .collect();
    for address in same {
        out.remove(&address);
        into.remove(&address);
    }
    Some((out, into))
}

/// Translate a VMA snapshot into the resident, permission-checked backing
/// that a hosted executor can publish while the guest is parked.
fn visit_resident_extents(m: &VirtualMemoryMap, mut visit: impl FnMut(usize, u64, usize, usize)) {
    use crate::environment::PAGE_SIZE;
    use crate::object::capability::memory_mapping::{AccessKind, AccessOp};

    if let Some(owner) = &m.owner
        && !m.is_shared
        && let Some(overlay) = owner.as_private_overlay()
    {
        // The overlay's own pages are writable; those it inherits stay
        // read-only until a store copies them.
        let first = (m.vmarea.start - m.vm_start) / PAGE_SIZE;
        let writable = m.permissions & m.maximum_permissions;
        overlay.visit_runs(
            first,
            m.vmarea.size() / PAGE_SIZE,
            &mut |page, count, pa, own| {
                let perms = if own {
                    writable
                } else {
                    writable & !(Perm::Write as usize)
                };
                visit(m.vm_start + page * PAGE_SIZE, pa, count * PAGE_SIZE, perms);
            },
        );
    } else if let Some(owner) = &m.owner {
        let first = (m.vmarea.start - m.vm_start) / PAGE_SIZE;
        owner.visit_resident_extents(
            first,
            m.vmarea.size() / PAGE_SIZE,
            &mut |page, count, pa| {
                let address = m.vm_start + page * PAGE_SIZE;
                let read = AccessKind {
                    op: AccessOp::Load,
                    vaddr: address,
                    size: Some(1),
                };
                // A private copy must be committed by the shared VM fault path
                // before any access that requires it can be published.
                if !m.is_shared && owner.private_fault_requires_copy(&read) {
                    return;
                }
                let mut perms =
                    owner.fault_page_permissions(&read, m.permissions) & m.maximum_permissions;
                let write = AccessKind {
                    op: AccessOp::Store,
                    ..read
                };
                if !m.is_shared && owner.private_fault_requires_copy(&write) {
                    perms &= !(Perm::Write as usize);
                }
                visit(address, pa, count * PAGE_SIZE, perms);
            },
        );
    } else if m.pmarea.start != 0 {
        visit(
            m.vmarea.start,
            m.pmarea.start,
            m.vmarea.size(),
            m.permissions,
        );
    }
}

#[cfg(not(target_os = "scarlet"))]
fn load_registers(task: &Task, tf: &Trapframe) -> Registers {
    let vcpu = task.vcpu.lock();
    Registers {
        x: tf.regs.reg.map(|r| r as u64),
        pc: tf.elr,
        sp: tf.sp,
        nzcv: tf.spsr as u32,
        q: vcpu.fpu.v.map(|[lo, hi]| lo as u128 | ((hi as u128) << 64)),
        fpcr: vcpu.fpu.fpcr as u32,
        fpsr: vcpu.fpu.fpsr as u32,
    }
}

#[cfg(not(target_os = "scarlet"))]
fn store_stop(task: &Task, tf: &mut Trapframe, guest: &GuestStop) {
    let regs = guest.registers;
    tf.elr = regs.pc;
    tf.sp = regs.sp;
    tf.regs.reg = regs.x.map(|r| r as usize);
    tf.spsr = u64::from(regs.nzcv);
    tf.tpidr_el0 = guest.tls;
    tf.esr_el1 = guest.esr;
    tf.far_el1 = guest.far;
    stop_profile::record(task, tf, guest.interrupted);
    let mut vcpu = task.vcpu.lock();
    vcpu.fpu_used = true;
    vcpu.fpu.v = regs.q.map(|q| [q as u64, (q >> 64) as u64]);
    vcpu.fpu.fpcr = u64::from(regs.fpcr);
    vcpu.fpu.fpsr = u64::from(regs.fpsr);
}

enum GuestRun {
    Trap,
    Resume,
    #[cfg(target_os = "ios")]
    RetryLoader,
}

impl GuestRun {
    #[cfg(not(target_os = "scarlet"))]
    fn from_stop(stop: &GuestStop) -> Self {
        if stop.interrupted {
            Self::Resume
        } else {
            Self::Trap
        }
    }
}

pub fn enter(tf: &mut Trapframe) -> ! {
    crate::arch::interrupt::enable_interrupts();
    loop {
        super::interrupts::dispatch_before_guest_entry(tf);
        scheduler::process_pending_events_before_user_return(tf);
        {
            let task = crate::task::mytask().unwrap_or_else(|| {
                let cpu = crate::arch::get_cpu().get_cpuid();
                let id = scheduler::current_task_id(cpu);
                let owner = id.and_then(scheduler::get_task_by_id).map(|task| (task.get_id(),task.running_cpu.load(Ordering::SeqCst),task.get_state()));
                panic!("No owned user Task on vCPU {cpu}, current={id:?} owner={owner:?}, guest pc={:#x}",tf.elr)
            });
            // The task's own address space, or the guest space it is in.
            #[cfg(guest_spaces)]
            let vm = crate::guest_space::active_vm(&task);
            #[cfg(not(guest_spaces))]
            let vm = task.vm_manager.clone();
            let result = vm.hosted_image().run(&vm, &task, tf);
            match result {
                Ok(GuestRun::Resume) => continue,
                Ok(GuestRun::Trap) => {}
                #[cfg(target_os = "ios")]
                Ok(GuestRun::RetryLoader) => {
                    // The execution lease has been dropped. The blocked stack
                    // must not own any mapping that teardown needs to reclaim.
                    tf.elr -= 4;
                    task.sleep(tf, 1_000_000);
                    continue;
                }
                Err(error) => {
                    crate::println!(
                        "[hosted] Task {} stopped at {:#x}: {}",
                        task.get_id(),
                        tf.elr,
                        error
                    );
                    task.exit_group(139);
                    scheduler::schedule(tf);
                    continue;
                }
            }
        }
        static TRACE: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| std::env::var_os("SCARLET_TRACE_USER_TRAPS").is_some());
        if *TRACE {
            std::eprintln!(
                "guest pid={} pc={:#x} esr={:#x} far={:#x} syscall={} args={:x?}",
                crate::task::mytask().unwrap().get_id(),
                tf.elr,
                tf.esr_el1,
                tf.far_el1,
                tf.get_syscall_number(),
                &tf.regs.reg[..6]
            );
        }
        crate::arch::trap::user::dispatch_user_trap(tf, 0);
        let cpu = crate::arch::get_cpu().get_cpuid();
        if scheduler::may_schedule_from_interrupt(cpu) && scheduler::take_deferred_reschedule(cpu) {
            scheduler::schedule(tf);
        }
    }
}
