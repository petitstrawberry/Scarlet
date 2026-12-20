//! VM memory slot management

extern crate alloc;

use crate::environment::PAGE_SIZE;
use alloc::vec::Vec;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemorySlotFlags {
    pub readonly: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemorySlot {
    pub slot_id: u32,
    pub guest_phys_addr: u64,
    pub memory_size: u64,
    pub userspace_addr: u64,
    pub flags: MemorySlotFlags,
}

impl MemorySlot {
    pub fn contains_gpa(&self, gpa: u64) -> bool {
        gpa >= self.guest_phys_addr && gpa < self.guest_phys_addr + self.memory_size
    }

    #[inline]
    pub fn gpa_to_userspace_addr(&self, gpa: u64) -> u64 {
        self.userspace_addr + (gpa - self.guest_phys_addr)
    }
}

pub struct MemorySlotManager {
    slots: Vec<MemorySlot>,
    generation: u64,
}

impl MemorySlotManager {
    pub fn new() -> Self {
        Self {
            slots: Vec::new(),
            generation: 0,
        }
    }

    /// Adds a slot, or replaces the one with its ID; a size of 0 removes it.
    ///
    /// Returns the old slot if it changed or went away. The caller must then
    /// unmap the guest range it covered before releasing the lock of the VM.
    pub fn set_slot(&mut self, slot: MemorySlot) -> Result<Option<MemorySlot>, &'static str> {
        let end = |start: u64| start.checked_add(slot.memory_size);
        if slot.memory_size != 0
            && ((slot.guest_phys_addr | slot.userspace_addr | slot.memory_size) % PAGE_SIZE as u64
                != 0
                || end(slot.guest_phys_addr).is_none()
                || end(slot.userspace_addr).is_none())
        {
            return Err("Memory slot is not page-aligned or wraps around");
        }
        let Some(index) = self.slots.iter().position(|s| s.slot_id == slot.slot_id) else {
            if slot.memory_size != 0 {
                self.slots.push(slot);
            }
            return Ok(None);
        };
        if self.slots[index] == slot {
            return Ok(None);
        }
        self.generation += 1;
        Ok(Some(if slot.memory_size == 0 {
            self.slots.remove(index)
        } else {
            core::mem::replace(&mut self.slots[index], slot)
        }))
    }

    /// Notes that the owner's addresses `start..=end` have new pages or none.
    ///
    /// Returns the guest ranges, as address and size, that are backed by them.
    /// The caller must unmap those before releasing the lock of the VM.
    pub fn host_range_changed(&mut self, start: u64, end: u64) -> Vec<(u64, u64)> {
        let start = start & !(PAGE_SIZE as u64 - 1);
        let end = end | (PAGE_SIZE as u64 - 1);
        let ranges: Vec<_> = self
            .slots
            .iter()
            .filter_map(|slot| {
                let first = start.max(slot.userspace_addr);
                let last = end.min(slot.userspace_addr + slot.memory_size - 1);
                (first <= last).then(|| {
                    let offset = first - slot.userspace_addr;
                    (slot.guest_phys_addr + offset, last - first + 1)
                })
            })
            .collect();
        if !ranges.is_empty() {
            self.generation += 1;
        }
        ranges
    }

    /// Changes whenever a slot that may be mapped does, or the memory behind
    /// one. A host address found through a slot may be mapped only while this
    /// is the same.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn find_slot(&self, gpa: u64) -> Option<&MemorySlot> {
        self.slots.iter().find(|s| s.contains_gpa(gpa))
    }
}

impl Default for MemorySlotManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(slot_id: u32, guest_phys_addr: u64, memory_size: u64) -> MemorySlot {
        MemorySlot {
            slot_id,
            guest_phys_addr,
            memory_size,
            userspace_addr: 0x10_0000,
            flags: MemorySlotFlags::default(),
        }
    }

    #[test_case]
    fn test_set_slot_returns_what_has_to_be_unmapped() {
        let mut slots = MemorySlotManager::new();
        let old = slot(1, 0x1000, 0x2000);

        // Nothing can be mapped for a new or an unchanged slot.
        assert_eq!(slots.set_slot(slot(0, 0x8000, 0x1000)), Ok(None));
        assert_eq!(slots.set_slot(old.clone()), Ok(None));
        assert_eq!(slots.set_slot(old.clone()), Ok(None));
        assert_eq!(slots.set_slot(slot(2, 0, 0)), Ok(None));
        assert_eq!(slots.generation(), 0);

        let moved = slot(1, 0x4000, 0x2000);
        assert_eq!(slots.set_slot(moved.clone()), Ok(Some(old)));
        assert_eq!(slots.generation(), 1);
        assert_eq!(slots.find_slot(0x1000), None);

        let mut readonly = moved.clone();
        readonly.flags.readonly = true;
        assert_eq!(slots.set_slot(readonly.clone()), Ok(Some(moved)));
        assert_eq!(slots.set_slot(slot(1, 0, 0)), Ok(Some(readonly)));
        assert_eq!(slots.generation(), 3);
        assert_eq!(slots.find_slot(0x4000), None);
        assert!(slots.find_slot(0x8000).is_some());
    }

    #[test_case]
    fn test_set_slot_rejects_ranges_that_cannot_be_mapped() {
        let mut slots = MemorySlotManager::new();
        assert!(slots.set_slot(slot(1, 0x1001, 0x1000)).is_err());
        assert!(slots.set_slot(slot(1, 0x1000, 0x1001)).is_err());
        assert!(slots.set_slot(slot(1, 0x1000, !0xfff)).is_err());
        assert_eq!(slots.find_slot(0x1000), None);
    }

    #[test_case]
    fn test_host_range_changed_finds_the_guest_ranges() {
        let mut slots = MemorySlotManager::new();
        // Two slots share host pages, as aliases of the same memory may.
        for (id, gpa) in [(1, 0x8000), (2, 0x4_0000)] {
            assert_eq!(slots.set_slot(slot(id, gpa, 0x3000)), Ok(None));
        }
        assert!(slots.host_range_changed(0, 0xf_ffff).is_empty());
        assert!(slots.host_range_changed(0x10_3000, 0x20_0000).is_empty());
        assert_eq!(slots.generation(), 0);

        let changed = slots.host_range_changed(0x10_1000, 0x10_1fff);
        assert_eq!(changed, [(0x9000, 0x1000), (0x4_1000, 0x1000)]);
        assert_eq!(slots.generation(), 1);
        let all = slots.host_range_changed(0, u64::MAX);
        assert_eq!(all, [(0x8000, 0x3000), (0x4_0000, 0x3000)]);
    }
}
