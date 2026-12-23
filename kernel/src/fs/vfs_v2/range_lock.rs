//! Advisory byte-range locks shared by every owner in the system.
//!
//! An owner is a process, as POSIX record locks have it, or an open
//! description. Locks of different owners conflict whatever their kinds. They
//! are independent of the whole-file locks of [`super::file_lock`].
//! Waiting for a contended range is not supported.

use super::core::VfsFileObject;
pub(crate) use super::file_lock::FileKey;
use crate::{
    fs::FileType,
    object::KernelObject,
    sync::{IrqSpinLock, sequence::IdSequence},
};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use scarlet_abi::{
    ERRNO_EAGAIN, ERRNO_EINVAL,
    fs::{ERRNO_ENOMEM, ERRNO_EOVERFLOW},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Shared,
    Exclusive,
}

#[derive(Clone, Copy)]
pub(crate) struct Record {
    key: FileKey,
    owner: u64,
    /// The process to report as the holder, or -1 for an open description.
    pub(crate) pid: i32,
    pub(crate) mode: Mode,
    pub(crate) range: Range,
}

/// Half-open file offsets. TOP includes the last representable off_t byte;
/// zero length means all remaining bytes, including future data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Range {
    pub(crate) start: u64,
    pub(crate) end: u64,
}
impl Range {
    pub(crate) const TOP: u64 = 1 << 63;

    pub(crate) fn new(base: i64, start: i64, len: i64) -> Result<Self, i32> {
        let start = base.checked_add(start).ok_or(ERRNO_EOVERFLOW)?;
        let (start, end) = if len < 0 {
            (start.checked_add(len).ok_or(ERRNO_EOVERFLOW)?, start as u64)
        } else if len == 0 {
            (start, Self::TOP)
        } else {
            let end = (start as i128) + (len as i128);
            if end > Self::TOP as i128 {
                return Err(ERRNO_EOVERFLOW);
            }
            (start, end as u64)
        };
        if start < 0 || end > Self::TOP || start as u64 >= end {
            return Err(ERRNO_EINVAL);
        }
        Ok(Self {
            start: start as u64,
            end,
        })
    }

    fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }
}

static LOCKS: IrqSpinLock<Vec<Record>> = IrqSpinLock::new(Vec::new());

/// The identity that locks on `object` use, or `None` if it takes no locks.
/// Regular files and devices take them.
pub(crate) fn file_key(object: &KernelObject) -> Option<FileKey> {
    let file = object.as_file()?.as_any().downcast_ref::<VfsFileObject>()?;
    match file.get_vfs_entry().node().file_type().ok()? {
        FileType::RegularFile | FileType::CharDevice(_) | FileType::BlockDevice(_) => {
            FileKey::of(file).ok()
        }
        _ => None,
    }
}

/// One lock owner. Dropping it releases its locks.
pub(crate) struct RangeLocks {
    owner: u64,
    /// Whether this owner ever took a lock. Most open descriptions never do.
    used: AtomicBool,
}

impl RangeLocks {
    pub(crate) fn new() -> Self {
        static OWNERS: IdSequence = IdSequence::new();
        Self {
            owner: OWNERS
                .reserve()
                .expect("range lock owner identities exhausted")
                .get(),
            used: AtomicBool::new(false),
        }
    }

    pub(crate) fn unlock_file(&self, key: FileKey) {
        if self.used.load(Ordering::Acquire) {
            LOCKS
                .lock()
                .retain(|r| r.owner != self.owner || r.key != key);
        }
    }

    pub(crate) fn unlock_all(&self) {
        if self.used.load(Ordering::Acquire) {
            LOCKS.lock().retain(|r| r.owner != self.owner);
        }
    }

    /// A lock of another owner that keeps this one from taking `mode`.
    pub(crate) fn conflict(&self, key: FileKey, mode: Mode, range: Range) -> Option<Record> {
        Self::find_conflict(&LOCKS.lock(), key, self.owner, mode, range)
    }

    fn find_conflict(
        locks: &[Record],
        key: FileKey,
        owner: u64,
        mode: Mode,
        range: Range,
    ) -> Option<Record> {
        locks
            .iter()
            .find(|r| {
                r.key == key
                    && r.owner != owner
                    && (mode == Mode::Exclusive || r.mode == Mode::Exclusive)
                    && r.range.overlaps(range)
            })
            .copied()
    }

    /// Set the mode of this owner's lock on `range`, or unlock it with `None`.
    /// Fails with `ERRNO_EAGAIN`, changing nothing, if another owner conflicts.
    pub(crate) fn update(
        &self,
        key: FileKey,
        pid: i32,
        mode: Option<Mode>,
        range: Range,
    ) -> Result<(), i32> {
        // Set first, so that a release racing with this call looks for locks.
        self.used.store(true, Ordering::Release);
        loop {
            let mut locks = LOCKS.lock();
            if mode.is_some_and(|mode| {
                Self::find_conflict(&locks, key, self.owner, mode, range).is_some()
            }) {
                return Err(ERRNO_EAGAIN);
            }
            // Replacing a subrange can split one existing interval and add a
            // new one. Owned intervals are disjoint, so two spare slots suffice.
            let needed = locks.len().checked_add(2).ok_or(ERRNO_ENOMEM)?;
            if needed <= locks.capacity() {
                replace(&mut locks, key, self.owner, pid, mode, range);
                return Ok(());
            }
            let capacity = locks.len().checked_mul(2).unwrap_or(needed).max(needed);
            drop(locks);
            // Never allocate or free while holding the global registry lock.
            let mut grown = Vec::new();
            grown.try_reserve(capacity).map_err(|_| ERRNO_ENOMEM)?;
            let mut locks = LOCKS.lock();
            if grown.capacity() > locks.capacity() && grown.capacity() > locks.len() {
                grown.extend(locks.iter().copied());
                core::mem::swap(&mut *locks, &mut grown);
            }
            drop(locks);
            drop(grown);
        }
    }
}

/// Called only with enough reserved storage. No allocation under LOCKS.
fn replace(
    locks: &mut Vec<Record>,
    key: FileKey,
    owner: u64,
    pid: i32,
    mode: Option<Mode>,
    range: Range,
) {
    let mut i = 0;
    while i < locks.len() {
        let record = locks[i];
        if record.key != key || record.owner != owner || !record.range.overlaps(range) {
            i += 1;
            continue;
        }
        let left = record.range.start < range.start;
        let right = range.end < record.range.end;
        match (left, right) {
            (true, true) => {
                locks[i].range.end = range.start;
                locks.push(Record {
                    range: Range {
                        start: range.end,
                        end: record.range.end,
                    },
                    ..record
                });
            }
            (true, false) => locks[i].range.end = range.start,
            (false, true) => locks[i].range.start = range.end,
            (false, false) => {
                locks.swap_remove(i);
                continue;
            }
        }
        i += 1;
    }
    let Some(mode) = mode else {
        return;
    };
    let mut added = Record {
        key,
        owner,
        pid,
        mode,
        range,
    };
    let mut i = 0;
    while i < locks.len() {
        let record = locks[i];
        if record.key == key
            && record.owner == owner
            && record.mode == mode
            && record.range.start <= added.range.end
            && added.range.start <= record.range.end
        {
            added.range.start = added.range.start.min(record.range.start);
            added.range.end = added.range.end.max(record.range.end);
            locks.swap_remove(i);
            // The expanded interval may now touch an earlier interval.
            i = 0;
        } else {
            i += 1;
        }
    }
    locks.push(added);
}

impl Drop for RangeLocks {
    fn drop(&mut self) {
        self.unlock_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::vfs_v2::VfsManager;

    fn file(vfs: &VfsManager, path: &str) -> KernelObject {
        vfs.open_at(None, path, scarlet_abi::fs::VFS_O_CREAT, 0o600)
            .unwrap()
    }

    fn description(object: &KernelObject) -> &RangeLocks {
        let file: &VfsFileObject = object.as_file().unwrap().as_any().downcast_ref().unwrap();
        file.range_locks()
    }

    fn range(start: i64, len: i64) -> Range {
        Range::new(0, start, len).unwrap()
    }

    #[test_case]
    fn descriptions_and_processes_contend_for_ranges() {
        let vfs = VfsManager::new();
        let (a, b) = (file(&vfs, "/file"), file(&vfs, "/file"));
        let key = file_key(&a).unwrap();
        let process = RangeLocks::new();
        let exclusive = Some(Mode::Exclusive);
        description(&a)
            .update(key, -1, exclusive, range(0, 10))
            .unwrap();
        // Another description of the same file, and a process, both conflict.
        for other in [description(&b), &process] {
            assert_eq!(
                other.update(key, 1, exclusive, range(9, 1)),
                Err(ERRNO_EAGAIN)
            );
            assert_eq!(
                other.conflict(key, Mode::Shared, range(0, 0)).unwrap().pid,
                -1
            );
            assert!(other.conflict(key, Mode::Exclusive, range(10, 0)).is_none());
        }
        process.update(key, 1, exclusive, range(10, 0)).unwrap();
        // Closing descriptors in the process leaves the description's lock.
        process.unlock_file(key);
        assert!(process.conflict(key, Mode::Shared, range(0, 1)).is_some());
        description(&a).update(key, -1, None, range(0, 5)).unwrap();
        process.update(key, 1, exclusive, range(0, 5)).unwrap();
        assert!(process.update(key, 1, exclusive, range(0, 6)).is_err());
    }

    #[test_case]
    fn a_descriptions_locks_last_until_its_last_duplicate_closes() {
        let vfs = VfsManager::new();
        let (a, b) = (file(&vfs, "/file"), file(&vfs, "/file"));
        let key = file_key(&a).unwrap();
        let shared = Some(Mode::Shared);
        description(&a)
            .update(key, -1, shared, range(0, 0))
            .unwrap();
        description(&b)
            .update(key, -1, shared, range(0, 0))
            .unwrap();
        let duplicate = a.clone();
        drop(a);
        let conflict = || description(&b).conflict(key, Mode::Exclusive, range(0, 0));
        assert!(conflict().is_some());
        drop(duplicate);
        assert!(conflict().is_none());
    }

    #[test_case]
    fn overlay_aliases_share_the_backing_files_ranges() {
        use crate::fs::vfs_v2::drivers::overlayfs::OverlayFS;
        use alloc::{string::ToString, vec};

        let source = VfsManager::new();
        let backing = file(&source, "/file");
        let (entry, mount) = source.resolve_path("/").unwrap();
        let overlay = OverlayFS::new(None, vec![(mount, entry)], "ranges".to_string()).unwrap();
        let overlaid = VfsManager::new_with_root(overlay)
            .open_at(None, "/file", 0, 0)
            .unwrap();
        let key = file_key(&backing).unwrap();
        assert!(file_key(&overlaid) == Some(key));
        description(&overlaid)
            .update(key, -1, Some(Mode::Exclusive), range(0, 1))
            .unwrap();
        assert!(
            description(&backing)
                .conflict(key, Mode::Shared, range(0, 1))
                .is_some()
        );
    }

    #[test_case]
    fn devices_take_locks_and_directories_do_not() {
        use crate::device::{char::tty::TtyDevice, manager::DeviceManager};
        use crate::fs::vfs_v2::drivers::devfs::DevFS;
        use alloc::{string::ToString, sync::Arc};

        let manager = DeviceManager::new_for_test();
        manager.register_device_with_name("node".to_string(), Arc::new(TtyDevice::new("node", 0)));
        let vfs = VfsManager::new();
        vfs.create_dir("/dev").unwrap();
        vfs.mount(DevFS::new_with_device_manager(&manager), "/dev", 0)
            .unwrap();
        assert!(file_key(&vfs.open_at(None, "/dev/node", 0, 0).unwrap()).is_some());
        assert!(file_key(&vfs.open_at(None, "/dev", 0, 0).unwrap()).is_none());
    }
}
