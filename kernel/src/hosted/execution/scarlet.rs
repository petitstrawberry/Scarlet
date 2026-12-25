//! Guests in address spaces of the Scarlet kernel below.
//!
//! The host keeps one address space per Scarlet address space. It caches the
//! extents the hosted page metadata publishes, as mappings of the shared memory
//! objects that hold this kernel's RAM. To run a guest, the thread of a hosted
//! CPU enters the address space, and comes back with the guest's trap as the
//! hardware reported it. So this kernel needs nothing its host does not offer
//! to its own guests: hosted kernels can run in each other to any depth.

use super::{
    Extent, GuestRun, Image, InterruptTarget,
    publication::{self, Changes, Publication},
};
use crate::{
    arch::Trapframe,
    environment::MAX_NUM_CPUS,
    sched::scheduler,
    task::Task,
    vm::{manager::VirtualMemoryManager, vmem::VirtualMemoryPermission as Perm},
};
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use scarlet_hosted_runtime::{
    run_gate::{MappingOutcome, RunGate, TaskId, WorkerId},
    scarlet::{AddressSpace, AddressSpaceMapping, LEAVE_REQUESTED, Thread, ThreadState},
};
use std::{
    io,
    sync::{LazyLock, OnceLock},
};

const CONDITION_FLAGS: u64 = 0xf000_0000;
/// ESR_ELx.EC of a trapped WFI or WFE.
const WAIT_CLASS: u64 = 0x01;

/// The host's address space for an [`Image`].
pub(in crate::hosted) struct Space {
    host: Arc<AddressSpace>,
    publication: Publication,
    gate: Arc<RunGate>,
}

impl Space {
    fn new(asid: u16) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Ok(Self {
            host: Arc::new(AddressSpace::new()?),
            publication: Publication::default(),
            gate: Arc::new(RunGate::new(WorkerId {
                address_space: asid as usize,
                image_generation: NEXT.fetch_add(1, Ordering::Relaxed),
            })),
        })
    }

    /// Bring the host's address space up to date with the published extents.
    /// Other threads in it are stopped first unless mappings are only added.
    fn publish(&mut self, image: &Image, vm: &VirtualMemoryManager) -> io::Result<()> {
        let Some(Changes { removed, added }) = self.publication.changes(image, vm) else {
            return Ok(());
        };
        let parked = if removed.is_empty() && !self.publication.resync_code {
            None
        } else {
            Some(publication::park(&self.gate, |permit| kick(permit.vcpu))?)
        };
        // Neighbours go in one call.
        let mut gone: Option<(usize, usize)> = None;
        for (address, extent) in &removed {
            gone = match gone {
                Some((start, end)) if end == *address => Some((start, end + extent.len)),
                previous => {
                    if let Some((start, end)) = previous {
                        self.host.unmap(start, end - start)?;
                    }
                    Some((*address, address + extent.len))
                }
            };
            if self.publication.installed.get(address) == Some(extent) {
                self.publication.installed.remove(address);
            }
        }
        if let Some((start, end)) = gone {
            self.host.unmap(start, end - start)?;
        }
        // Code this kernel wrote must reach the guest's instruction fetch.
        if core::mem::take(&mut self.publication.resync_code) {
            for extent in self.publication.installed.values() {
                synchronize_code(extent)?;
            }
        }
        let mut mappings = Vec::with_capacity(added.len());
        for (address, extent) in &added {
            synchronize_code(extent)?;
            let mut address = *address as u64;
            crate::hosted::memory::visit_host_extents(
                extent.pa,
                extent.len,
                |backing, offset, _, len| {
                    mappings.push(AddressSpaceMapping {
                        address,
                        length: len as u64,
                        offset: offset as u64,
                        memory: backing.handle(),
                        permissions: extent.perms as u32 & 7,
                    });
                    address += len as u64;
                },
            )?;
        }
        self.host.map(&mappings)?;
        self.publication.installed.extend(added);
        if let Some(parked) = parked {
            parked
                .finish_after_mapping_ack(MappingOutcome::Committed)
                .map_err(|_| io::Error::other("Address space retired"))?;
        }
        Ok(())
    }
}

fn synchronize_code(extent: &Extent) -> io::Result<()> {
    if !Perm::Execute.contained_in(extent.perms) {
        return Ok(());
    }
    crate::hosted::memory::visit_host_extents(extent.pa, extent.len, |_, _, alias, len| {
        // SAFETY: the alias covers `len` mapped bytes of this extent.
        unsafe { scarlet_hosted_runtime::synchronize_instructions(alias.as_ptr().cast(), len) }
    })
}

/// The threads of the hosted CPUs.
static THREADS: [OnceLock<Thread>; MAX_NUM_CPUS] = [const { OnceLock::new() }; MAX_NUM_CPUS];
static INTERRUPTS: LazyLock<Arc<InterruptTarget>> =
    LazyLock::new(|| Arc::new(InterruptTarget::HostThread));

/// The calling thread is hosted CPU `cpu` from now on.
pub(in crate::hosted) fn bind_cpu(cpu: usize) {
    THREADS[cpu]
        .set(Thread::current())
        .expect("A hosted CPU keeps its thread");
}

/// Stop the guest that runs, or is about to, on hosted CPU `cpu`.
pub(super) fn kick(cpu: usize) {
    let thread = THREADS[cpu].get().expect("A hosted CPU has a thread");
    thread.leave().expect("The thread of a hosted CPU lives");
}

pub(super) fn quiesce(image: &Image) {
    if let Some(space) = image.host_space.read().unwrap().as_ref() {
        publication::quiesce(&space.gate, |permit| kick(permit.vcpu));
    }
}

pub(super) fn try_parked(image: &Image) -> bool {
    image
        .host_space
        .try_read()
        .is_ok_and(|space| space.as_ref().is_none_or(|space| space.gate.try_parked()))
}

/// Code in `image` changed in place: refresh the guest's instruction view.
pub(super) fn invalidate_code(image: &Image) {
    if let Some(space) = image.host_space.write().unwrap().as_mut() {
        space.publication.resync_code = true;
    }
}

/// Run `task`'s guest code on this hosted CPU's thread until it traps.
pub(super) fn run(
    image: &Arc<Image>,
    vm: &VirtualMemoryManager,
    task: &Task,
    tf: &mut Trapframe,
) -> io::Result<GuestRun> {
    let (permit, gate, host, _irq) = {
        // Shared: entries of other threads proceed together; a change to the
        // mappings (exclusive) waits for them, and stops the running ones.
        let _transaction = vm.mapping_transaction_shared();
        let current = image
            .host_space
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|space| space.publication.is_current(image));
        if !current {
            let mut space = image.host_space.write().unwrap();
            if space.is_none() {
                *space = Some(Space::new(vm.get_asid())?);
            }
            space.as_mut().unwrap().publish(image, vm)?;
        }
        let space = image.host_space.read().unwrap();
        let space = space.as_ref().unwrap();
        // The permit names the CPU whose thread runs the guest: stay on it
        // until the guest has stopped.
        let irq = crate::sync::irq_guard::IrqGuard::new();
        if !crate::address_space::may_return_to_user(task) {
            return Ok(GuestRun::Resume);
        }
        let id = task.get_id();
        let generation = scheduler::get_task_pool()
            .task_generation(id)
            .expect("Running Task") as u64;
        let permit = space
            .gate
            .issue(
                TaskId { id, generation },
                crate::arch::get_cpu().get_cpuid(),
            )
            .map_err(|error| {
                io::Error::other(alloc::format!("Address space cannot admit Task: {error:?}"))
            })?;
        (permit, space.gate.clone(), space.host.clone(), irq)
    };
    let mut state = load(task, tf);
    super::super::interrupts::guest_entered(permit, Arc::downgrade(&INTERRUPTS));
    let result = host.enter(&mut state);
    super::super::interrupts::guest_stopped(permit);
    gate.acknowledge_stop(permit);
    result?;
    store(task, tf, &state);
    let interrupted = state.reason == LEAVE_REQUESTED;
    let waits = !interrupted && state.syndrome >> 26 == WAIT_CLASS;
    if waits {
        // As on a CPU with nothing to wait for: a yield.
        tf.elr += 4;
    }
    super::stop_profile::record(task, tf, interrupted);
    Ok(if interrupted || waits {
        GuestRun::Resume
    } else {
        GuestRun::Trap
    })
}

fn load(task: &Task, tf: &Trapframe) -> ThreadState {
    let mut state = ThreadState::new();
    state.x = tf.regs.reg.map(|value| value as u64);
    state.sp = tf.sp;
    state.pc = tf.elr;
    state.pstate = tf.spsr & CONDITION_FLAGS;
    state.tls = tf.tpidr_el0;
    let vcpu = task.vcpu.lock();
    state.q = vcpu
        .fpu
        .v
        .map(|[low, high]| u128::from(low) | u128::from(high) << 64);
    state.fpcr = vcpu.fpu.fpcr;
    state.fpsr = vcpu.fpu.fpsr;
    state
}

fn store(task: &Task, tf: &mut Trapframe, state: &ThreadState) {
    tf.regs.reg = state.x.map(|value| value as usize);
    tf.sp = state.sp;
    tf.elr = state.pc;
    tf.spsr = state.pstate;
    tf.tpidr_el0 = state.tls;
    tf.esr_el1 = state.syndrome;
    tf.far_el1 = state.address;
    let mut vcpu = task.vcpu.lock();
    vcpu.fpu_used = true;
    vcpu.fpu.v = state.q.map(|value| [value as u64, (value >> 64) as u64]);
    vcpu.fpu.fpcr = state.fpcr;
    vcpu.fpu.fpsr = state.fpsr;
}
