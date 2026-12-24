//! Lifetime of the pages behind mappings of tmpfs files.

use super::*;
use crate::fs::vfs_v2::cache::CacheId;
use crate::fs::vfs_v2::manager::VfsManager;
use crate::library::std::usercopy::{copy_from_user, copy_to_user};
use crate::object::KernelObject;
use crate::object::capability::memory_mapping::{
    AccessKind, AccessOp, sys_memory_map, sys_memory_unmap,
};
use crate::task::{CloneFlags, Task, clear_mock_current_task, set_mock_current_task};
use crate::vm::vmem::VirtualMemoryPermission;

const MAP_SHARED: usize = 1;
const READ_WRITE: usize = 3;

struct Fixture {
    task: Arc<Task>,
    frame: crate::arch::Trapframe,
    file: KernelObject,
    handle: u32,
    cache: CacheId,
}

impl Fixture {
    fn new() -> Self {
        let tmpfs = TmpFS::new(0);
        let fs_id = tmpfs.fs_id().get();
        let vfs = VfsManager::new_with_root(tmpfs);
        vfs.create_file("/mapped", FileType::RegularFile).unwrap();
        let file = vfs.open("/mapped", 0x02).unwrap();
        let file_id = file.as_file().unwrap().metadata().unwrap().file_id;
        let task = Arc::new(crate::task::new_user_task("tmpfs-mapping".into(), 0));
        task.init();
        set_mock_current_task(task.clone());
        let frame = crate::test::syscall_frame(&task);
        let handle = task.handle_table.insert(file.clone()).unwrap();
        Self {
            task,
            frame,
            file,
            handle,
            cache: CacheId::new((fs_id << 32) | (file_id & 0xFFFF_FFFF)),
        }
    }

    fn map(&mut self, pages: usize, flags: usize) -> usize {
        for (index, value) in [
            self.handle as usize,
            0,
            pages * PAGE_SIZE,
            READ_WRITE,
            flags,
            0,
        ]
        .into_iter()
        .enumerate()
        {
            self.frame.set_arg(index, value);
        }
        let address = sys_memory_map(&mut self.frame);
        assert_ne!(address, usize::MAX);
        address
    }

    fn unmap(&mut self, address: usize, pages: usize) {
        self.frame.set_arg(0, address);
        self.frame.set_arg(1, pages * PAGE_SIZE);
        assert_eq!(sys_memory_unmap(&mut self.frame), 0);
    }

    fn access(&self, vaddr: usize, op: AccessOp) {
        self.task
            .vm_manager
            .lazy_map_page_with(AccessKind {
                op,
                vaddr,
                size: None,
            })
            .unwrap();
    }

    fn cached(&self) -> Option<u64> {
        PageCacheManager::global().resident_range(self.cache, 0, 1)[0]
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        clear_mock_current_task();
    }
}

/// Evict everything that may be evicted, whatever the cursor's position.
fn reclaim_all() {
    let mut idle = 0;
    while idle < 64 {
        if PageCacheManager::global().reclaim_clean_pages(64) == 0 {
            idle += 1;
        } else {
            idle = 0;
        }
    }
}

#[test_case]
fn reclaim_keeps_the_pages_of_a_shared_mapping() {
    let mut fixture = Fixture::new();
    // A hole: its page is loaded by the mapping's read and stays clean.
    fixture
        .file
        .as_file()
        .unwrap()
        .truncate(PAGE_SIZE as u64)
        .unwrap();
    let address = fixture.map(1, MAP_SHARED);
    fixture.access(address, AccessOp::Load);
    let page = fixture.cached();
    assert!(page.is_some());
    reclaim_all();
    assert_eq!(fixture.cached(), page);
}

#[test_case]
fn a_store_after_a_read_through_a_mapping_stays_in_the_file() {
    let mut fixture = Fixture::new();
    fixture
        .file
        .as_file()
        .unwrap()
        .truncate(PAGE_SIZE as u64)
        .unwrap();
    let address = fixture.map(1, MAP_SHARED);
    fixture.access(address, AccessOp::Load);
    // The first store has to fault, or nothing records that the page changed.
    assert_eq!(
        fixture
            .task
            .vm_manager
            .get_root_page_table()
            .unwrap()
            .translate(address)
            .map(|paddr| paddr & !(PAGE_SIZE as u64 - 1)),
        fixture.cached()
    );
    let writable = VirtualMemoryPermission::Write as usize;
    let map = fixture.task.vm_manager.search_memory_map(address).unwrap();
    let access = |op| AccessKind {
        op,
        vaddr: address,
        size: None,
    };
    let owner = map.owner.as_ref().unwrap();
    assert_eq!(
        owner.fault_page_permissions(&access(AccessOp::Load), map.permissions) & writable,
        0
    );
    assert_ne!(
        owner.fault_page_permissions(&access(AccessOp::Store), map.permissions) & writable,
        0
    );
    drop(map);
    copy_to_user(&fixture.task, address, b"stored").unwrap();
    fixture.unmap(address, 1);
    reclaim_all();
    let mut bytes = [0; 6];
    fixture
        .file
        .as_file()
        .unwrap()
        .read_at(0, &mut bytes)
        .unwrap();
    assert_eq!(&bytes, b"stored");
}

/// A mapping that names no sharing mode is private. Mapping the file again,
/// for longer, must not free what fork copies from the first mapping.
#[test_case]
fn fork_after_a_longer_mapping_of_the_same_file_copies_live_pages() {
    let mut fixture = Fixture::new();
    fixture.file.as_file().unwrap().write(b"contents").unwrap();
    let first = fixture.map(1, 0);
    let second = fixture.map(8, 0);
    for address in [first, second] {
        let map = fixture.task.vm_manager.search_memory_map(address).unwrap();
        assert_eq!(map.pmarea.start, 0, "no page outside the page cache");
    }
    let child = fixture.task.clone_task(CloneFlags::default()).unwrap();
    let mut bytes = [0; 8];
    copy_from_user(&child, first, &mut bytes).unwrap();
    assert_eq!(&bytes, b"contents");

    // Read first, then written: the private page takes the store.
    fixture.access(first, AccessOp::Load);
    copy_to_user(&fixture.task, first, b"private!").unwrap();
    copy_from_user(&fixture.task, first, &mut bytes).unwrap();
    assert_eq!(&bytes, b"private!");
    copy_from_user(&child, first, &mut bytes).unwrap();
    assert_eq!(&bytes, b"contents");
    let file = fixture.file.clone();
    file.as_file().unwrap().read_at(0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"contents");
}
