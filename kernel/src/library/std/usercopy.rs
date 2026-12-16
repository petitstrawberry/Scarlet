use crate::environment::PAGE_SIZE;
use crate::vm::manager::VirtualMemoryManager;
use scarlet_abi::data_model::AbiDataModel;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserCopyError {
    NullPointer,
    AddressOverflow,
    TranslationError,
    Aliasing,
}

pub fn copy_from_user(
    task: &crate::task::Task,
    user_addr: usize,
    dst: &mut [u8],
) -> Result<(), UserCopyError> {
    copy_from_user_inner::<false>(task, user_addr, dst, 0..0)
}

/// Copy directly into owned backing while rejecting aliases of its full range.
///
/// Each source chunk is resolved once, checked against `backing`, and copied
/// from that same resolved pointer. There is no separate preflight/retranslation
/// window. The copy primitive is overlap-safe as a defensive guarantee too.
/// On an error a prefix may already have been written; callers must clean it
/// and retain their device/CPU access reservation through that cleanup.
pub(crate) fn copy_from_user_disjoint(
    task: &crate::task::Task,
    user_addr: usize,
    dst: &mut [u8],
    backing: core::ops::Range<usize>,
) -> Result<(), UserCopyError> {
    copy_from_user_inner::<true>(task, user_addr, dst, backing)
}

fn copy_from_user_inner<const DISJOINT: bool>(
    task: &crate::task::Task,
    user_addr: usize,
    dst: &mut [u8],
    backing: core::ops::Range<usize>,
) -> Result<(), UserCopyError> {
    if dst.is_empty() {
        return Ok(());
    }
    if user_addr == 0 {
        return Err(UserCopyError::NullPointer);
    }
    #[cfg(feature = "unikernel")]
    if task.uses_direct_kernel_buffers() {
        let end = user_addr
            .checked_add(dst.len())
            .ok_or(UserCopyError::AddressOverflow)?;
        if DISJOINT && user_addr < backing.end && end > backing.start {
            return Err(UserCopyError::Aliasing);
        }
        // SAFETY: In direct-call unikernel mode the application shares the
        // kernel address space, so the byte range is addressed directly.
        unsafe {
            core::ptr::copy(user_addr as *const u8, dst.as_mut_ptr(), dst.len());
        }
        return Ok(());
    }
    check_range(user_addr, dst.len())?;

    // Shared until a chunk needs a fault; then exclusive from that chunk on.
    let mut copied = 0usize;
    let mut shared = true;
    'transaction: loop {
        let mapping = if shared {
            task.vm_manager.mapping_transaction_shared()
        } else {
            task.vm_manager.mapping_transaction()
        };
        while copied < dst.len() {
            let current_vaddr = user_addr + copied;
            let page_off = current_vaddr & (PAGE_SIZE - 1);
            let chunk_len = core::cmp::min(dst.len() - copied, PAGE_SIZE - page_off);
            let kaddr = match mapping.read_alias(current_vaddr) {
                Some(kaddr) => kaddr,
                None if mapping.needs_exclusive() => {
                    shared = false;
                    continue 'transaction;
                }
                None => return Err(UserCopyError::TranslationError),
            };

            if DISJOINT {
                let source_end = kaddr
                    .checked_add(chunk_len)
                    .ok_or(UserCopyError::AddressOverflow)?;
                if kaddr < backing.end && source_end > backing.start {
                    return Err(UserCopyError::Aliasing);
                }
                // SAFETY: the task translation supplies this readable chunk and the
                // destination slice supplies writable storage. `copy` tolerates
                // aliasing, unlike the ordinary usercopy fast path below.
                unsafe {
                    core::ptr::copy(kaddr as *const u8, dst[copied..].as_mut_ptr(), chunk_len)
                };
            } else {
                // SAFETY: ordinary usercopy callers provide kernel-owned disjoint
                // destination storage and a translated readable user source chunk.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        kaddr as *const u8,
                        dst[copied..].as_mut_ptr(),
                        chunk_len,
                    )
                };
            }

            copied += chunk_len;
        }

        return Ok(());
    }
}

pub fn copy_to_user(
    task: &crate::task::Task,
    user_addr: usize,
    src: &[u8],
) -> Result<(), UserCopyError> {
    #[cfg(feature = "unikernel")]
    if task.uses_direct_kernel_buffers() {
        if src.is_empty() {
            return Ok(());
        }
        if user_addr == 0 {
            return Err(UserCopyError::NullPointer);
        }
        user_addr
            .checked_add(src.len())
            .ok_or(UserCopyError::AddressOverflow)?;
        // SAFETY: In direct-call unikernel mode the application shares the
        // kernel address space, so the byte range is addressed directly.
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), user_addr as *mut u8, src.len());
        }
        return Ok(());
    }
    copy_to_user_inner(&task.vm_manager, user_addr, src)
        .map(|_| ())
        .map_err(|(_, error)| error)
}

/// Copy the accessible prefix and report its length.
pub(crate) fn copy_to_user_prefix(
    vm: &VirtualMemoryManager,
    user_addr: usize,
    src: &[u8],
) -> usize {
    match copy_to_user_inner(vm, user_addr, src) {
        Ok(count) | Err((count, _)) => count,
    }
}

fn copy_to_user_inner(
    vm: &VirtualMemoryManager,
    user_addr: usize,
    src: &[u8],
) -> Result<usize, (usize, UserCopyError)> {
    if src.is_empty() {
        return Ok(0);
    }
    if user_addr == 0 {
        return Err((0, UserCopyError::NullPointer));
    }
    check_range(user_addr, src.len()).map_err(|error| (0, error))?;

    // Shared until a chunk needs a fault; then exclusive from that chunk on.
    let mut copied = 0usize;
    let mut shared = true;
    'transaction: loop {
        let mapping = if shared {
            vm.mapping_transaction_shared()
        } else {
            vm.mapping_transaction()
        };
        while copied < src.len() {
            let current_vaddr = user_addr + copied;
            let page_off = current_vaddr & (PAGE_SIZE - 1);
            let chunk_len = core::cmp::min(src.len() - copied, PAGE_SIZE - page_off);
            let kaddr = match mapping.write_alias(current_vaddr) {
                Some(kaddr) => kaddr,
                None if mapping.needs_exclusive() => {
                    shared = false;
                    continue 'transaction;
                }
                None => return Err((copied, UserCopyError::TranslationError)),
            };

            unsafe {
                core::ptr::copy_nonoverlapping(
                    src[copied..copied + chunk_len].as_ptr(),
                    kaddr as *mut u8,
                    chunk_len,
                );
            }

            copied += chunk_len;
        }

        return Ok(copied);
    }
}

// Reject arithmetic wrap before any page is translated or copied. This checks
// representation only; each page still needs the VM's access checks, and a
// later mapping failure can still leave an already-copied prefix.
fn check_range(address: usize, len: usize) -> Result<(), UserCopyError> {
    AbiDataModel::NATIVE
        .user_address(address as u64)
        .and_then(|address| address.check_range(len as u64))
        .map_err(|_| UserCopyError::AddressOverflow)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn wrapping_ranges_fail_before_copying() {
        let task = crate::task::new_user_task("usercopy-range".into(), 1);
        let mut bytes = [0xa5; 2];
        assert_eq!(
            copy_from_user(&task, usize::MAX, &mut bytes),
            Err(UserCopyError::AddressOverflow)
        );
        assert_eq!(bytes, [0xa5; 2]);
        assert_eq!(
            copy_to_user(&task, usize::MAX, &bytes),
            Err(UserCopyError::AddressOverflow)
        );
    }

    #[test_case]
    fn empty_and_null_copy_contract() {
        let task = crate::task::new_user_task("usercopy-empty".into(), 1);
        assert_eq!(copy_from_user(&task, 0, &mut []), Ok(()));
        assert_eq!(copy_to_user(&task, 0, &[]), Ok(()));
        assert_eq!(
            copy_from_user(&task, 0, &mut [0]),
            Err(UserCopyError::NullPointer)
        );
        assert_eq!(
            copy_to_user(&task, 0, &[0]),
            Err(UserCopyError::NullPointer)
        );
        assert_eq!(check_range(usize::MAX, 1), Ok(()));
    }
}
