//! Boot-owned Sv48 tables, in use until the kernel installs its own.

use crate::environment::PAGE_SIZE;
use crate::mem::address::PhysAddr;
use crate::vm::direct_map::{DirectMapRegions, DirectMapWindow, MAX_DIRECT_MAP_REGIONS};

const ENTRIES: usize = 512;
type Table = [u64; ENTRIES];

const VALID: u64 = 1 << 0;
const READ: u64 = 1 << 1;
const WRITE: u64 = 1 << 2;
const EXECUTE: u64 = 1 << 3;
const ACCESSED: u64 = 1 << 6;
const DIRTY: u64 = 1 << 7;
const RAM_FLAGS: u64 = VALID | READ | WRITE | ACCESSED | DIRTY;
/// The bootstrap image; the kernel's own tables split its permissions.
pub(super) const IMAGE_FLAGS: u64 = RAM_FLAGS | EXECUTE;
pub(super) const FDT_FLAGS: u64 = VALID | READ | ACCESSED;

/// A root, and for each of the image, its identity alias and the FDT a table
/// of 1 GiB entries and up to two of 2 MiB entries.
const STUB_TABLE_COUNT: usize = 10;
pub(super) const STUB_TABLES_SIZE: usize = STUB_TABLE_COUNT * PAGE_SIZE;

#[repr(C, align(4096))]
pub(super) struct StubTables([Table; STUB_TABLE_COUNT]);

/// The tables `entry.S` fills. They are in use while `.bss` is cleared, so the
/// BSP's linker script keeps them out of it.
#[unsafe(link_section = ".boot_stub_tables")]
pub(super) static mut STUB_TABLES: StubTables = StubTables([[0; ENTRIES]; STUB_TABLE_COUNT]);

/// Each end of a region can need one table of 2 MiB and one of 4 KiB entries.
/// The rest is for tables of 1 GiB entries, one per 512 GiB.
const DIRECT_MAP_TABLE_COUNT: usize = MAX_DIRECT_MAP_REGIONS * 4 + 8;

#[repr(C, align(4096))]
struct DirectMapTables([Table; DIRECT_MAP_TABLE_COUNT]);

static mut DIRECT_MAP_TABLES: DirectMapTables =
    DirectMapTables([[0; ENTRIES]; DIRECT_MAP_TABLE_COUNT]);

/// Add the discovered RAM to the tables in use.
///
/// `load_offset` is the image's link address less its physical address, to
/// reach the tables, which entries name by physical address.
///
/// # Safety
///
/// The boot hart must run alone on `STUB_TABLES`, with `.bss` cleared, and call
/// this once.
pub(super) unsafe fn map_direct_map(
    window: DirectMapWindow,
    regions: &DirectMapRegions,
    load_offset: usize,
) -> Result<(), &'static str> {
    let mut used = 0;
    for index in 0..regions.len() {
        let area = regions
            .get(index)
            .ok_or("invalid direct-map region")?
            .area();
        let mut pa = area.start;
        while pa <= area.end {
            let va = window
                .phys_to_virt(PhysAddr::new(pa))
                .ok_or("boot direct-map address outside window")?
                .as_usize();
            // The largest page that both addresses and the rest allow.
            let shift = [30, 21]
                .into_iter()
                .find(|shift| {
                    let mask = (1u64 << shift) - 1;
                    pa & mask == 0 && va as u64 & mask == 0 && area.end - pa >= mask
                })
                .unwrap_or(12);
            // SAFETY: The caller owns every table reached from the root.
            unsafe { map_leaf(va, pa, shift, load_offset, &mut used)? };
            pa = pa
                .checked_add(1 << shift)
                .ok_or("boot mapping end overflows")?;
        }
    }
    // SAFETY: All new entries are complete, valid supervisor translations.
    unsafe { core::arch::asm!("sfence.vma", options(nostack)) };
    Ok(())
}

/// Map one page of `1 << leaf_shift` bytes. `used` counts the tables taken.
unsafe fn map_leaf(
    va: usize,
    pa: u64,
    leaf_shift: usize,
    load_offset: usize,
    used: &mut usize,
) -> Result<(), &'static str> {
    let mut table = (&raw mut STUB_TABLES).cast::<u64>();
    let mut shift = 39;
    loop {
        // SAFETY: `table` is a boot table, and the index is below 512.
        let entry = unsafe { table.add((va >> shift) & (ENTRIES - 1)) };
        let mut value = unsafe { entry.read_volatile() };
        if shift == leaf_shift {
            if value != 0 {
                return Err("boot direct map overlaps another mapping");
            }
            // SAFETY: as above.
            unsafe { entry.write_volatile((pa >> 12) << 10 | RAM_FLAGS) };
            return Ok(());
        }
        if value == 0 {
            if *used == DIRECT_MAP_TABLE_COUNT {
                return Err("boot direct-map tables exhausted");
            }
            // SAFETY: The index was just checked.
            let next = unsafe { (&raw mut DIRECT_MAP_TABLES).cast::<Table>().add(*used) };
            *used += 1;
            value = ((next as usize).wrapping_sub(load_offset) as u64 >> 12) << 10 | VALID;
            // SAFETY: as above. The new table is empty.
            unsafe { entry.write_volatile(value) };
        } else if value & (READ | WRITE | EXECUTE) != 0 {
            return Err("boot direct map overlaps another mapping");
        }
        table = (((value >> 10) << 12) as usize).wrapping_add(load_offset) as *mut u64;
        shift -= 9;
    }
}
