//! Placement of memory BARs that no firmware assigned.
//!
//! A kernel entered without firmware that enumerates PCI, such as by the
//! Linux boot protocol on QEMU virt, finds every BAR at zero. The host
//! bridge's `ranges` give the windows of PCI memory space the CPU reaches;
//! each unassigned memory BAR is placed in one of them, naturally aligned and
//! clear of the BARs that are already assigned.
//!
//! Drivers use a BAR's base as the CPU physical address, so only windows whose
//! PCI and CPU addresses are equal are used. I/O space is not assigned.

extern crate alloc;

use alloc::vec::Vec;

/// `ranges` space codes in the high cell of a PCI address.
const SPACE_MEMORY32: u32 = 0b10;
const SPACE_MEMORY64: u32 = 0b11;

/// A window of PCI memory space, and where the next allocation in it may go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Window {
    pub base: u64,
    /// Exclusive end.
    pub end: u64,
    next: u64,
}

impl Window {
    pub const fn new(base: u64, size: u64) -> Self {
        Self {
            base,
            end: base.saturating_add(size),
            next: base,
        }
    }

    /// Reserves `size` bytes aligned to `size`, clear of `assigned`.
    fn allocate(&mut self, size: u64, assigned: &[(u64, u64)]) -> Option<u64> {
        if !size.is_power_of_two() {
            return None;
        }
        let mut base = align_up(self.next, size)?;
        loop {
            let end = base.checked_add(size)?;
            if end > self.end {
                return None;
            }
            match assigned
                .iter()
                .find(|&&(start, len)| start < end && base < start.saturating_add(len))
            {
                Some(&(start, len)) => base = align_up(start.saturating_add(len), size)?,
                None => {
                    self.next = end;
                    return Some(base);
                }
            }
        }
    }
}

/// The memory windows of a host bridge.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Windows {
    /// 32-bit memory space, below 4 GiB.
    pub memory32: Option<Window>,
    /// 64-bit memory space.
    pub memory64: Option<Window>,
}

impl Windows {
    /// Reads the identity-mapped memory windows of a host bridge's `ranges`:
    /// entries of a three-cell PCI address, a parent address of
    /// `parent_address_cells` cells and a size of `size_cells` cells. The
    /// largest window of each kind is kept.
    pub fn from_ranges(ranges: &[u8], parent_address_cells: usize, size_cells: usize) -> Self {
        let mut windows = Self::default();
        let entry_cells = 3 + parent_address_cells + size_cells;
        if parent_address_cells == 0
            || parent_address_cells > 2
            || size_cells == 0
            || size_cells > 2
        {
            return windows;
        }
        let cells: Vec<u32> = ranges
            .chunks_exact(4)
            .map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        for entry in cells.chunks_exact(entry_cells) {
            let space = (entry[0] >> 24) & 0b11;
            let child = (u64::from(entry[1]) << 32) | u64::from(entry[2]);
            let parent = read_cells(&entry[3..3 + parent_address_cells]);
            let size = read_cells(&entry[3 + parent_address_cells..]);
            if child != parent || size == 0 {
                continue;
            }
            let window = Window::new(child, size);
            let slot = match space {
                SPACE_MEMORY32 => &mut windows.memory32,
                SPACE_MEMORY64 => &mut windows.memory64,
                _ => continue,
            };
            if slot.is_none_or(|kept| kept.end - kept.base < size) {
                *slot = Some(window);
            }
        }
        windows
    }

    pub const fn is_empty(&self) -> bool {
        self.memory32.is_none() && self.memory64.is_none()
    }

    /// Places a BAR of `size` bytes. A 64-bit BAR goes to 64-bit space when
    /// there is room, else to 32-bit space; a 32-bit BAR only to 32-bit space
    /// below 4 GiB.
    pub fn allocate(&mut self, size: u64, is_64bit: bool, assigned: &[(u64, u64)]) -> Option<u64> {
        if is_64bit
            && let Some(window) = self.memory64.as_mut()
            && let Some(base) = window.allocate(size, assigned)
        {
            return Some(base);
        }
        let window = self.memory32.as_mut()?;
        let base = window.allocate(size, assigned)?;
        if !is_64bit && base.checked_add(size)? > 1 << 32 {
            return None;
        }
        Some(base)
    }
}

fn read_cells(cells: &[u32]) -> u64 {
    cells
        .iter()
        .fold(0u64, |value, &cell| (value << 32) | u64::from(cell))
}

const fn align_up(value: u64, alignment: u64) -> Option<u64> {
    match value.checked_add(alignment - 1) {
        Some(sum) => Some(sum & !(alignment - 1)),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    /// The `ranges` of QEMU virt's PCIe host with highmem.
    #[rustfmt::skip]
    fn qemu_virt_ranges() -> Vec<u8> {
        cells(&[
            0x0100_0000, 0, 0, 0, 0x3eff_0000, 0, 0x0001_0000, // I/O
            0x0200_0000, 0, 0x1000_0000, 0, 0x1000_0000, 0, 0x2eff_0000, // 32-bit
            0x0300_0000, 0x80, 0, 0x80, 0, 0x80, 0, // 64-bit
        ])
    }

    #[test_case]
    fn test_parses_qemu_virt_windows() {
        let windows = Windows::from_ranges(&qemu_virt_ranges(), 2, 2);
        assert_eq!(
            windows.memory32,
            Some(Window::new(0x1000_0000, 0x2eff_0000))
        );
        assert_eq!(
            windows.memory64,
            Some(Window::new(0x80_0000_0000, 0x80_0000_0000))
        );
    }

    #[test_case]
    fn test_skips_translated_windows() {
        let ranges = cells(&[0x0200_0000, 0, 0x1000_0000, 0, 0x5000_0000, 0, 0x1000_0000]);
        assert!(Windows::from_ranges(&ranges, 2, 2).is_empty());
    }

    #[test_case]
    fn test_allocates_aligned_and_apart() {
        let mut windows = Windows::from_ranges(&qemu_virt_ranges(), 2, 2);
        assert_eq!(windows.allocate(0x1000, false, &[]), Some(0x1000_0000));
        assert_eq!(windows.allocate(0x4000, false, &[]), Some(0x1000_4000));
        assert_eq!(windows.allocate(0x4000, true, &[]), Some(0x80_0000_0000));
    }

    #[test_case]
    fn test_avoids_assigned_bars() {
        let mut windows = Windows::from_ranges(&qemu_virt_ranges(), 2, 2);
        let assigned = [(0x1000_0000, 0x2000)];
        assert_eq!(
            windows.allocate(0x1000, false, &assigned),
            Some(0x1000_2000)
        );
    }

    #[test_case]
    fn test_64bit_bar_falls_back_to_32bit_space() {
        let ranges = cells(&[0x0200_0000, 0, 0x1000_0000, 0, 0x1000_0000, 0, 0x2eff_0000]);
        let mut windows = Windows::from_ranges(&ranges, 2, 2);
        assert_eq!(windows.allocate(0x4000, true, &[]), Some(0x1000_0000));
    }
}
