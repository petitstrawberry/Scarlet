//! The vDSO: one small function per system call, in pages every process shares.

use super::{arch, syscall::SYSCALLS};
use crate::{
    abi::vdso::SharedObject,
    environment::PAGE_SIZE,
    mem::page::ContiguousPages,
    sync::Once,
    vm::{manager::VirtualMemoryManager, vmem::VirtualMemoryPermission as Perm},
};
use alloc::{format, vec::Vec};

const ENTRY: usize = arch::VDSO_ENTRY;

/// The image's pages, and where its code starts in them.
struct Image {
    pages: ContiguousPages,
    count: usize,
    text: usize,
}

// Written once, before it is shared.
unsafe impl Send for Image {}
unsafe impl Sync for Image {}

static IMAGE: Once<Option<Image>> = Once::new();

/// The addresses of a process's vDSO.
pub(super) struct Mapping {
    /// The ELF header.
    pub base: usize,
    /// The code.
    pub text: usize,
}

/// Map the vDSO into `vm`.
pub(super) fn map_into(vm: &VirtualMemoryManager) -> Result<Mapping, &'static str> {
    let image = IMAGE
        .call_once(load_image)
        .as_ref()
        .ok_or("No memory for the Zircon vDSO")?;
    let user = Perm::User as usize | Perm::Read as usize;
    let pages: Vec<(u64, usize)> = (0..image.count)
        .map(|index| {
            let offset = index * PAGE_SIZE;
            let execute = if offset >= image.text {
                Perm::Execute as usize
            } else {
                0
            };
            (image.pages.as_paddr() + offset as u64, user | execute)
        })
        .collect();
    let base = vm.map_shared_physical_pages(&pages)?;
    Ok(Mapping {
        base,
        text: base + image.text,
    })
}

/// Whether the system call `number`, made at `pc`, comes from its own function in
/// the vDSO code at `text`.
pub(super) fn is_call_site(text: usize, number: usize, pc: usize) -> bool {
    number < SYSCALLS.len() && pc == text + number * ENTRY + arch::VDSO_CALL
}

fn load_image() -> Option<Image> {
    let image = build_image();
    let count = image.bytes.len().div_ceil(PAGE_SIZE);
    let pages = ContiguousPages::new(count)?;
    let alias = crate::vm::addr::phys_to_virt(pages.as_paddr());
    // SAFETY: fresh pages that hold the whole image, not yet shared.
    unsafe {
        core::ptr::copy_nonoverlapping(image.bytes.as_ptr(), alias as *mut u8, image.bytes.len())
    };
    crate::arch::sync_icache_for_execution(alias, image.bytes.len());
    Some(Image {
        pages,
        count,
        text: image.text,
    })
}

fn build_image() -> crate::abi::vdso::Image {
    const _: () = assert!(SYSCALLS.len() <= arch::VDSO_CALLS);
    let text: Vec<u8> = (0..SYSCALLS.len()).flat_map(arch::vdso_entry).collect();
    let names: Vec<_> = SYSCALLS
        .iter()
        .map(|(name, _)| (*name, format!("_{name}")))
        .collect();
    let functions: Vec<(&str, usize)> = names
        .iter()
        .enumerate()
        .flat_map(|(index, (name, alias))| [(*name, index * ENTRY), (alias, index * ENTRY)])
        .collect();
    SharedObject {
        soname: "libzircon.so",
        version: None,
        functions: &functions,
        text: &text,
        separate_text: true,
    }
    .build(arch::MACHINE)
}

#[cfg(test)]
mod tests {
    use super::{arch::VDSO_CALL as CALL, *};

    #[test_case]
    fn each_call_is_accepted_only_from_its_own_entry() {
        let image = build_image();
        for number in 0..SYSCALLS.len() {
            let entry = image.text + number * ENTRY;
            assert_eq!(image.bytes[entry..][..ENTRY], arch::vdso_entry(number));
            assert!(is_call_site(image.text, number, entry + CALL));
            assert!(!is_call_site(image.text, number + 1, entry + CALL));
            assert!(!is_call_site(image.text, number, entry + CALL + 4));
        }
        let past = image.text + SYSCALLS.len() * ENTRY + CALL;
        assert!(!is_call_site(image.text, SYSCALLS.len(), past));
    }
}
