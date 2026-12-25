//! The vDSO: one small function per system call, in one VMO that every process
//! maps.

use super::{
    arch,
    object::rights,
    status::Result,
    syscall::{self, SYSCALLS, UNIMPLEMENTED},
    vmar::{Request, Vmar, option},
    vmo::Vmo,
};
use crate::{abi::vdso::SharedObject, sync::Once, vm::manager::VirtualMemoryManager};
use alloc::{format, sync::Arc, vec::Vec};

const ENTRY: usize = arch::VDSO_ENTRY;

/// What a program may do with the VMO of the vDSO.
pub(super) const RIGHTS: u32 =
    rights::BASIC | rights::READ | rights::EXECUTE | rights::MAP | rights::GET_PROPERTY;

struct Image {
    vmo: Arc<Vmo>,
    text: usize,
}

static IMAGE: Once<Result<Image>> = Once::new();

/// A process's vDSO.
pub(super) struct Mapped {
    pub vmo: Arc<Vmo>,
    /// The address of the ELF header.
    pub base: usize,
    /// The address of the code.
    pub text: usize,
}

/// Map the vDSO into a new region of `root`, for as long as the process lives.
pub(super) fn map(vm: &VirtualMemoryManager, root: &Vmar) -> Result<Mapped> {
    let image = IMAGE
        .call_once(|| {
            let image = build_image();
            let vmo = Vmo::new(image.bytes.len(), false)?;
            vmo.base.set_name(b"vdso/stable");
            vmo.write(0, &image.bytes)?;
            Ok(Image {
                vmo,
                text: image.text,
            })
        })
        .as_ref()
        .map_err(|status| *status)?;
    let size = image.vmo.size();
    let region = root.allocate(option::CAN_MAP, 0, size)?;
    for (permissions, start, end) in [
        (option::READ, 0, image.text),
        (option::READ | option::EXECUTE, image.text, size),
    ] {
        region.map(
            vm,
            Request {
                options: permissions | option::SPECIFIC,
                offset: start,
                vmo: &image.vmo,
                rights: RIGHTS,
                vmo_offset: start,
                length: end - start,
                fixed: true,
            },
        )?;
    }
    Ok(Mapped {
        vmo: image.vmo.clone(),
        base: region.start,
        text: region.start + image.text,
    })
}

/// Whether the system call `number`, made at `pc`, comes from its own function in
/// the vDSO code at `text`.
pub(super) fn is_call_site(text: usize, number: usize, pc: usize) -> bool {
    number < syscall::COUNT && pc == text + number * ENTRY + arch::VDSO_CALL
}

fn build_image() -> crate::abi::vdso::Image {
    const _: () = assert!(syscall::COUNT <= arch::VDSO_CALLS);
    let text: Vec<u8> = (0..syscall::COUNT).flat_map(arch::vdso_entry).collect();
    let names: Vec<_> = SYSCALLS
        .iter()
        .map(|(name, _)| *name)
        .chain(UNIMPLEMENTED.iter().copied())
        .map(|name| (name, format!("_{name}")))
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
        for number in 0..syscall::COUNT {
            let entry = image.text + number * ENTRY;
            assert_eq!(image.bytes[entry..][..ENTRY], arch::vdso_entry(number));
            assert!(is_call_site(image.text, number, entry + CALL));
            assert!(!is_call_site(image.text, number + 1, entry + CALL));
            assert!(!is_call_site(image.text, number, entry + CALL + 4));
        }
        let past = image.text + syscall::COUNT * ENTRY + CALL;
        assert!(!is_call_site(image.text, syscall::COUNT, past));
    }
}
