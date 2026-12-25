//! What a backend whose guests have an address space of their own has put into
//! it, and what has to change there before a guest may run.

use super::{
    Extent, Extents, Image, admission_cache, changed_extents, map_version, refresh_changed_extents,
    refresh_extents,
};
use crate::vm::{manager::VirtualMemoryManager, vmem::VirtualMemoryMap};
use alloc::{collections::BTreeMap, vec::Vec};
use core::sync::atomic::Ordering;
use scarlet_hosted_runtime::run_gate::{MappingOutcome, ParkedWorker, RunGate, RunPermit};
use std::io;

#[derive(Default)]
pub(super) struct Publication {
    /// What the address space holds, by guest address.
    pub installed: BTreeMap<usize, Extent>,
    admission: admission_cache::Cache<VirtualMemoryMap, Extents>,
    /// Code changed in place, so instruction fetches need a fresh view.
    pub resync_code: bool,
}

/// Extents to take out, then extents to put in, each in address order.
pub(super) struct Changes {
    pub removed: Vec<(usize, Extent)>,
    pub added: Vec<(usize, Extent)>,
}

impl Publication {
    /// Whether the address space already has what the VM and its owners hold.
    pub(super) fn is_current(&self, image: &Image) -> bool {
        !self.resync_code
            && self.admission.generation()
                == Some(image.publication_generation.load(Ordering::Acquire))
            && self.admission.owners_current(map_version)
    }

    /// What changed since the last call, or `None` if there is nothing to do.
    pub(super) fn changes(&mut self, image: &Image, vm: &VirtualMemoryManager) -> Option<Changes> {
        let (mut retired, mut fresh) = (Vec::new(), Vec::new());
        let (old, new) =
            if refresh_changed_extents(&mut self.admission, image, vm, &mut retired, &mut fresh) {
                // Only what changed: the extents that went and those that came,
                // less any that did both (a VMA split keeps its pages).
                let mut old: Vec<(usize, Extent)> = retired.into_iter().flatten().collect();
                let mut new: Vec<(usize, Extent)> = fresh.into_iter().flatten().collect();
                old.sort_by_key(|(address, _)| *address);
                new.sort_by_key(|(address, _)| *address);
                (old, new)
            } else {
                if !refresh_extents(&mut self.admission, image, vm) && !self.resync_code {
                    return None;
                }
                let desired = self
                    .admission
                    .values()
                    .flat_map(|extents| {
                        extents
                            .iter()
                            .map(|(&address, extent)| (address, extent.clone()))
                    })
                    .collect();
                let installed = self
                    .installed
                    .iter()
                    .map(|(address, extent)| (*address, extent.clone()))
                    .collect();
                (installed, desired)
            };
        let removed: Vec<_> = changed_extents(&old, &new).cloned().collect();
        let added: Vec<_> = changed_extents(&new, &old).cloned().collect();
        (!removed.is_empty() || !added.is_empty() || self.resync_code)
            .then_some(Changes { removed, added })
    }
}

/// Keep guests out of an address space, and wait until those inside stopped.
pub(super) fn park(gate: &RunGate, kick: impl Fn(&RunPermit)) -> io::Result<ParkedWorker<'_>> {
    let barrier = gate
        .close_for_mapping()
        .map_err(|_| io::Error::other("Address space unavailable"))?;
    barrier.issued_permits().iter().for_each(kick);
    barrier
        .wait()
        .map_err(|_| io::Error::other("Address space retired"))
}

/// Stop every thread in an address space before its mappings change.
pub(super) fn quiesce(gate: &RunGate, kick: impl Fn(&RunPermit)) {
    if !gate.try_parked()
        && let Ok(parked) = park(gate, kick)
    {
        let _ = parked.finish_after_mapping_ack(MappingOutcome::Restored);
    }
}
