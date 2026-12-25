//! Logical CPU slots, independent of the local APIC identifiers of firmware.

use crate::environment::MAX_NUM_CPUS;
use crate::sync::Once;

struct CpuInventory {
    apic_ids: [u32; MAX_NUM_CPUS],
    len: usize,
}

impl CpuInventory {
    /// The boot CPU takes slot 0, the slot of its entry stack. CPUs beyond the
    /// kernel's capacity get no slot; the second value counts them.
    fn new(boot: u32, all: impl Iterator<Item = u32>) -> Result<(Self, usize), &'static str> {
        let mut inventory = Self {
            apic_ids: [0; MAX_NUM_CPUS],
            len: 1,
        };
        inventory.apic_ids[0] = boot;
        let mut saw_boot = false;
        let mut left_out = 0;
        for apic_id in all {
            if apic_id == boot && !saw_boot {
                saw_boot = true;
                continue;
            }
            if inventory.logical_id(apic_id).is_some() {
                return Err("duplicate local APIC ID");
            }
            if inventory.len == MAX_NUM_CPUS {
                left_out += 1;
                continue;
            }
            inventory.apic_ids[inventory.len] = apic_id;
            inventory.len += 1;
        }
        if !saw_boot {
            return Err("boot CPU is missing from the firmware's inventory");
        }
        Ok((inventory, left_out))
    }

    fn logical_id(&self, apic_id: u32) -> Option<usize> {
        self.apic_ids[..self.len]
            .iter()
            .position(|&id| id == apic_id)
    }
}

static CPUS: Once<CpuInventory> = Once::new();

/// Record the CPUs of this machine. Returns how many did not fit; the caller
/// must leave those parked.
pub(crate) fn init(boot: u32, all: impl Iterator<Item = u32>) -> Result<usize, &'static str> {
    let (inventory, left_out) = CpuInventory::new(boot, all)?;
    assert!(CPUS.get().is_none(), "CPU inventory is boot-immutable");
    CPUS.call_once(|| inventory);
    Ok(left_out)
}

pub(crate) fn count() -> usize {
    CPUS.get().map_or(1, |cpus| cpus.len)
}

pub(crate) fn apic_id(cpu_id: usize) -> Option<u32> {
    let cpus = CPUS.get()?;
    cpus.apic_ids[..cpus.len].get(cpu_id).copied()
}

pub(crate) fn logical_id(apic_id: u32) -> Option<usize> {
    CPUS.get()?.logical_id(apic_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn sparse_apic_ids_use_bounded_logical_slots() {
        let (cpus, left_out) = CpuInventory::new(17, [2, 17, u32::MAX].into_iter()).unwrap();
        assert_eq!(left_out, 0);
        assert_eq!(cpus.logical_id(17), Some(0));
        assert_eq!(cpus.logical_id(2), Some(1));
        assert_eq!(cpus.logical_id(u32::MAX), Some(2));
        assert_eq!(cpus.logical_id(0), None);
    }

    #[test_case]
    fn surplus_cpus_are_counted_and_bad_inventories_rejected() {
        let (cpus, left_out) = CpuInventory::new(0, 0..MAX_NUM_CPUS as u32 + 3).unwrap();
        assert_eq!((cpus.len, left_out), (MAX_NUM_CPUS, 3));
        assert!(CpuInventory::new(0, [1, 2].into_iter()).is_err());
        assert!(CpuInventory::new(0, [0, 1, 1].into_iter()).is_err());
        assert!(CpuInventory::new(0, [0, 0].into_iter()).is_err());
    }
}
