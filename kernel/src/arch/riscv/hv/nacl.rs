//! The SBI's nested acceleration extension, for guests that are hypervisors.
//!
//! Such a guest accesses many CSRs of the hypervisor extension each time that it
//! enters or leaves its own guest, and each access is an exit to us. With this
//! extension, it leaves the values in memory that it shares with us, and a single
//! call has us take them over and enter its guest. When that is left, we put the
//! values that the guest wants to see there.

use super::guest_vcpu::GuestVcpu;
use super::mmu::TranslationOwner;
use super::nested::number;
use super::sbi::SbiError;
use super::vm::Riscv64VmObject;
use crate::arch::Trapframe;
use crate::hypervisor::types::VmExit;

/// Extension ID.
pub const NACL: u64 = 0x4E41_434C;

/// The first page is for the features, and an array of CSRs follows.
const PAGE: u64 = 4096;
const CSRS: usize = 1024;
pub(super) const CSRS_PER_PAGE: usize = 512;
pub(super) const PAGES: u64 = 1 + (CSRS / CSRS_PER_PAGE) as u64;

// In the first page, in words.
pub(super) const REGISTERS: usize = 0;
pub(super) const AUTOSWAP_FLAGS: usize = 0x200 / 8;
pub(super) const AUTOSWAP_HSTATUS: usize = AUTOSWAP_FLAGS + 1;
pub(super) const FENCES: usize = 0x800 / 8;
pub(super) const DIRTY: usize = 0xf80 / 8;

pub(super) const FENCE_WORDS: usize = 4;
pub(super) const MAX_FENCES: usize = (DIRTY - FENCES) / FENCE_WORDS;
pub(super) const DIRTY_WORDS: usize = CSRS / 64;

pub(super) const FLAG_HSTATUS: u64 = 1 << 0;
pub(super) const FENCE_PENDING: u64 = 1 << 63;

const ALL: u64 = u64::MAX;

/// A page of shared memory. The guest may change it at any time.
struct SharedPage(*mut u64);

impl SharedPage {
    fn read(&self, index: usize) -> u64 {
        assert!(index < CSRS_PER_PAGE);
        // SAFETY: the index is within the page, which stays mapped while the
        // closure that has it runs.
        unsafe { core::ptr::read_volatile(self.0.add(index)) }
    }

    fn write(&self, index: usize, value: u64) {
        assert!(index < CSRS_PER_PAGE);
        // SAFETY: as above.
        unsafe { core::ptr::write_volatile(self.0.add(index), value) };
    }
}

/// The place of a CSR in the array.
pub(super) fn csr_index(csr: u32) -> usize {
    ((csr & 0xc00) >> 2 | csr & 0xff) as usize
}

/// The page and the place in it of a CSR.
fn csr_location(csr: u32) -> (u64, usize) {
    let index = csr_index(csr);
    (1 + (index / CSRS_PER_PAGE) as u64, index % CSRS_PER_PAGE)
}

/// Access a page of the memory that `guest` shares. `None` if there is none, or
/// if the page cannot be there now.
fn with_page<R>(
    vm: &Riscv64VmObject,
    base: Option<u64>,
    page: u64,
    f: impl FnOnce(SharedPage) -> R,
) -> Option<R> {
    vm.with_guest_page(base? + page * PAGE, true, |page| f(SharedPage(page.cast())))
        .ok()
        .flatten()
}

/// Write the CSRs that `is_selected` to the shared memory.
fn publish(vm: &Riscv64VmObject, guest: &mut GuestVcpu, is_selected: impl Fn(u32) -> bool) {
    let base = guest.nested.shared_memory;
    for page in 1..PAGES {
        let csrs = number::ALL
            .into_iter()
            .filter(|csr| csr_location(*csr).0 == page && is_selected(*csr));
        if csrs.clone().next().is_none() {
            continue;
        }
        with_page(vm, base, page, |shared| {
            for csr in csrs {
                if let Some(value) = guest.read_hypervisor_csr(csr) {
                    shared.write(csr_location(csr).1, value);
                }
            }
        });
    }
}

/// Tell the guest that it changed a CSR by an instruction.
pub(super) fn publish_csr(vm: &Riscv64VmObject, guest: &mut GuestVcpu, csr: u32) {
    if guest.nested.shared_memory.is_some() {
        // The same bits show up in several of them.
        const INTERRUPTS: [u32; 6] = [
            number::HIDELEG,
            number::HIE,
            number::HIP,
            number::HVIP,
            number::VSIE,
            number::VSIP,
        ];
        let is_related = INTERRUPTS.contains(&csr);
        publish(vm, guest, |other| {
            other == csr || is_related && INTERRUPTS.contains(&other)
        });
    }
}

/// Tell the guest what the CSRs are after a run of its guest.
pub(super) fn publish_exit(vm: &Riscv64VmObject, guest: &mut GuestVcpu) {
    let base = guest.nested.shared_memory;
    if base.is_none() {
        return;
    }
    with_page(vm, base, 0, |shared| swap_hstatus(guest, &shared));
    publish(vm, guest, |csr| csr != number::HGEIP);
}

fn swap_hstatus(guest: &mut GuestVcpu, shared: &SharedPage) {
    if shared.read(AUTOSWAP_FLAGS) & FLAG_HSTATUS != 0 {
        let old = guest.nested.swap_hstatus(shared.read(AUTOSWAP_HSTATUS));
        shared.write(AUTOSWAP_HSTATUS, old);
    }
}

/// Handle a call of the extension. The trapframe's PC is past the ECALL. Returns
/// the exit to make before the guest tries again.
pub(super) fn handle_call(
    vm: &Riscv64VmObject,
    guest: &mut GuestVcpu,
    translations: &mut TranslationOwner,
    trapframe: &mut Trapframe,
) -> Option<VmExit> {
    // The host may have taken the memory away. It has to be there before anything
    // is taken out of it.
    if let Some(base) = guest.nested.shared_memory {
        for page in 0..PAGES {
            if let Err(exit) = vm.with_guest_page(base + page * PAGE, true, |_| ()) {
                trapframe.set_pc(trapframe.get_current_pc().wrapping_sub(4));
                return Some(exit);
            }
        }
    }
    let argument = |index: usize| trapframe.regs.reg[index] as u64;
    let (function, arguments) = (argument(16), [argument(10), argument(11), argument(12)]);
    let result = match function {
        // All four features exist.
        0 => Ok((arguments[0] < 4).into()),
        1 => share_memory(vm, guest, arguments),
        2 => sync_csrs(vm, guest, arguments[0]),
        3 => sync_fences(vm, guest, translations, arguments[0]),
        4 => match enter_guest(vm, guest, translations, trapframe) {
            Ok(()) => return None,
            Err(error) => Err(error),
        },
        _ => Err(SbiError::NotSupported),
    };
    let (error, value) = match result {
        Ok(value) => (0, value),
        Err(error) => (error as i64 as u64, 0),
    };
    trapframe.regs.reg[10] = error as usize;
    trapframe.regs.reg[11] = value as usize;
    None
}

fn share_memory(
    vm: &Riscv64VmObject,
    guest: &mut GuestVcpu,
    [low, high, flags]: [u64; 3],
) -> Result<u64, SbiError> {
    if flags != 0 {
        return Err(SbiError::InvalidParameter);
    }
    if [low, high] == [ALL; 2] {
        guest.nested.shared_memory = None;
        return Ok(0);
    }
    if low % PAGE != 0 {
        return Err(SbiError::InvalidParameter);
    }
    if high != 0 || low.checked_add(PAGES * PAGE).is_none() {
        return Err(SbiError::InvalidAddress);
    }
    for page in 0..PAGES {
        with_page(vm, Some(low), page, |_| ()).ok_or(SbiError::InvalidAddress)?;
    }
    guest.nested.shared_memory = Some(low);
    publish(vm, guest, |_| true);
    Ok(0)
}

/// Take over the CSRs that the guest marked, among those that `is_selected`.
fn load_csrs(
    vm: &Riscv64VmObject,
    guest: &mut GuestVcpu,
    is_selected: impl Fn(u32) -> bool,
) -> Result<(), SbiError> {
    let base = guest.nested.shared_memory;
    let dirty = with_page(vm, base, 0, |shared| {
        let mut dirty = [0; DIRTY_WORDS];
        for csr in number::ALL.into_iter().filter(|csr| is_selected(*csr)) {
            let index = csr_index(csr);
            dirty[index / 64] |= 1 << (index % 64);
        }
        for (index, dirty) in dirty.iter_mut().enumerate() {
            let old = shared.read(DIRTY + index);
            let selected = *dirty;
            *dirty = old & selected;
            if *dirty != 0 {
                shared.write(DIRTY + index, old & !selected);
            }
        }
        dirty
    })
    .ok_or(SbiError::NoSharedMemory)?;
    for page in 1..PAGES {
        let is_dirty = |csr: u32| {
            let index = csr_index(csr);
            dirty[index / 64] >> (index % 64) & 1 != 0
        };
        let csrs = number::ALL
            .into_iter()
            .filter(|csr| csr_location(*csr).0 == page && is_dirty(*csr));
        if csrs.clone().next().is_none() {
            continue;
        }
        with_page(vm, base, page, |shared| {
            for csr in csrs {
                guest.write_hypervisor_csr(csr, shared.read(csr_location(csr).1));
            }
        })
        .ok_or(SbiError::NoSharedMemory)?;
    }
    Ok(())
}

fn sync_csrs(vm: &Riscv64VmObject, guest: &mut GuestVcpu, csr: u64) -> Result<u64, SbiError> {
    let is_selected = |other: u32| csr == ALL || csr == other.into();
    if !number::ALL.into_iter().any(is_selected) {
        return Err(SbiError::InvalidParameter);
    }
    load_csrs(vm, guest, is_selected)?;
    publish(vm, guest, is_selected);
    Ok(0)
}

/// What an entry of the fence array asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fence {
    /// HFENCE.GVMA, for a VMID and addresses if given.
    Memory(Option<u64>, Option<(u64, u64)>),
    /// HFENCE.VVMA.
    Guest,
}

impl Fence {
    fn decode(config: u64, first_page: u64, pages: u64) -> Option<Self> {
        let shift = 12 + (config >> 48 & 0x7f) as u32;
        let vmid = config >> 16 & 0x3fff;
        let address = |page: u64| page.checked_mul(1u64.checked_shl(shift)?);
        let start = address(first_page);
        let end = first_page.checked_add(pages).and_then(address);
        // One that wraps around is for everything.
        let range = start.zip(end);
        Some(match config >> 56 & 0xf {
            0 => Self::Memory(None, range),
            1 => Self::Memory(None, None),
            2 => Self::Memory(Some(vmid), range),
            3 => Self::Memory(Some(vmid), None),
            4..=7 => Self::Guest,
            _ => return None,
        })
    }
}

fn sync_fences(
    vm: &Riscv64VmObject,
    guest: &mut GuestVcpu,
    translations: &mut TranslationOwner,
    entry: u64,
) -> Result<u64, SbiError> {
    let selected = match entry {
        ALL => 0..MAX_FENCES,
        entry if entry < MAX_FENCES as u64 => entry as usize..entry as usize + 1,
        _ => return Err(SbiError::InvalidParameter),
    };
    let mut fences = [None; MAX_FENCES];
    with_page(vm, guest.nested.shared_memory, 0, |shared| {
        for (fence, entry) in fences.iter_mut().zip(selected) {
            let word = FENCES + entry * FENCE_WORDS;
            let config = shared.read(word);
            if config & FENCE_PENDING != 0 {
                *fence = Fence::decode(config, shared.read(word + 1), shared.read(word + 3));
                shared.write(word, config & !FENCE_PENDING);
            }
        }
    })
    .ok_or(SbiError::NoSharedMemory)?;
    for fence in fences.into_iter().flatten() {
        match fence {
            Fence::Memory(vmid, range) => vm.fence_own_shadows(guest.id(), vmid, range),
            Fence::Guest => translations.expect_stale_guests(),
        }
    }
    Ok(0)
}

/// Do everything that is needed to enter the guest's guest.
fn enter_guest(
    vm: &Riscv64VmObject,
    guest: &mut GuestVcpu,
    translations: &mut TranslationOwner,
    trapframe: &mut Trapframe,
) -> Result<(), SbiError> {
    load_csrs(vm, guest, |_| true)?;
    sync_fences(vm, guest, translations, ALL)?;
    let base = guest.nested.shared_memory;
    with_page(vm, base, 0, |shared| {
        swap_hstatus(guest, &shared);
        for (index, register) in trapframe.regs.reg.iter_mut().enumerate().skip(1) {
            *register = shared.read(REGISTERS + index) as usize;
        }
    })
    .ok_or(SbiError::NoSharedMemory)?;
    trapframe.set_pc(guest.return_from_supervisor());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn csrs_have_the_places_of_the_specification() {
        assert_eq!(csr_index(number::VSSTATUS), 0);
        assert_eq!(csr_index(number::VSATP), 0x80);
        assert_eq!(csr_index(number::HSTATUS), 0x100);
        assert_eq!(csr_index(number::HGATP), 0x180);
        assert_eq!(csr_index(number::HGEIP), 0x312);
        assert_eq!(MAX_FENCES, 60);
    }

    #[test_case]
    fn fence_entries_decode() {
        let config = |kind: u64, order: u64, vmid: u64| {
            FENCE_PENDING | kind << 56 | order << 48 | vmid << 16 | 0x1234
        };
        let range = Some((0x8020_0000, 0x8060_0000));
        for (config, expected) in [
            (config(0, 9, 0), Some(Fence::Memory(None, range))),
            (config(1, 0, 0), Some(Fence::Memory(None, None))),
            (config(2, 9, 5), Some(Fence::Memory(Some(5), range))),
            (config(3, 0, 5), Some(Fence::Memory(Some(5), None))),
            (config(6, 0, 5), Some(Fence::Guest)),
            (config(2, 0x7f, 5), Some(Fence::Memory(Some(5), None))),
            (config(8, 0, 5), None),
        ] {
            assert_eq!(Fence::decode(config, 0x401, 2), expected, "{config:#x}");
        }
    }
}
