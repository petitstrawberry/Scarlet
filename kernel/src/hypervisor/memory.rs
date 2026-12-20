//! VM memory slot management

extern crate alloc;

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
    slots: alloc::vec::Vec<MemorySlot>,
    generation: u64,
}

impl MemorySlotManager {
    pub fn new() -> Self {
        Self {
            slots: alloc::vec::Vec::new(),
            generation: 0,
        }
    }

    /// Adds a slot, or replaces the one with its ID; a size of 0 removes it.
    ///
    /// Returns the old slot if it changed or went away. The caller must then
    /// unmap the guest range it covered before releasing the lock of the VM.
    #[must_use]
    pub fn set_slot(&mut self, slot: MemorySlot) -> Option<MemorySlot> {
        let Some(index) = self.slots.iter().position(|s| s.slot_id == slot.slot_id) else {
            if slot.memory_size != 0 {
                self.slots.push(slot);
            }
            return None;
        };
        if self.slots[index] == slot {
            return None;
        }
        self.generation += 1;
        Some(if slot.memory_size == 0 {
            self.slots.remove(index)
        } else {
            core::mem::replace(&mut self.slots[index], slot)
        })
    }

    /// Changes whenever a slot that may be mapped does. A host address found
    /// through a slot may be mapped only while this is the same.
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
        assert_eq!(slots.set_slot(slot(0, 0x8000, 0x1000)), None);
        assert_eq!(slots.set_slot(old.clone()), None);
        assert_eq!(slots.set_slot(old.clone()), None);
        assert_eq!(slots.set_slot(slot(2, 0, 0)), None);
        assert_eq!(slots.generation(), 0);

        let moved = slot(1, 0x4000, 0x2000);
        assert_eq!(slots.set_slot(moved.clone()), Some(old));
        assert_eq!(slots.generation(), 1);
        assert_eq!(slots.find_slot(0x1000), None);

        let mut readonly = moved.clone();
        readonly.flags.readonly = true;
        assert_eq!(slots.set_slot(readonly.clone()), Some(moved));
        assert_eq!(slots.set_slot(slot(1, 0, 0)), Some(readonly));
        assert_eq!(slots.generation(), 3);
        assert_eq!(slots.find_slot(0x4000), None);
        assert!(slots.find_slot(0x8000).is_some());
    }
}
