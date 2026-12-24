use super::*;
use crate::environment::PAGE_SIZE;
use crate::fs::vfs_v2::cache::CacheId;
use crate::mem::page_cache::PageCacheManager;
use crate::object::capability::memory_mapping::{AccessKind, AccessOp, MappingRequest};

fn request(pages: usize, is_shared: bool) -> MappingRequest {
    MappingRequest {
        offset: 0,
        length: pages * PAGE_SIZE,
        is_shared,
        permissions: 3,
        private_demand: false,
        allow_shorter: false,
    }
}

/// One mapping going away says nothing about the others: it must leave the
/// file's cached pages and contents alone.
#[test_case]
fn unmapping_keeps_the_pages_of_other_mappings_and_the_file() {
    let (_device, fs, node) = create_writeback_test_file();
    fs.write_block_cached(300, &vec![b'A'; 1024]).unwrap();
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    let cached = || PageCacheManager::global().resident_range(cache_id, 0, 1)[0];
    let file = fs.open(&node, 0).unwrap();

    let shared = 0x40_0000;
    file.prepare_mapping(request(1, true)).unwrap();
    file.on_mapped(shared, 0, PAGE_SIZE, 0);
    let page = file
        .resolve_fault(
            &AccessKind {
                op: AccessOp::Load,
                vaddr: shared,
                size: None,
            },
            0,
            shared,
        )
        .unwrap()
        .paddr_page_base;
    assert_eq!(cached(), Some(page));

    // A second mapping that names no sharing mode, through a handle that only
    // reads. Its pages come from the page cache too, not from a snapshot.
    let reader = fs.open(&node, 0).unwrap();
    let info = reader
        .prepare_mapping(request(1, false))
        .unwrap()
        .info
        .unwrap();
    assert_eq!(info.paddr, 0);
    let other = 0x50_0000;
    reader.on_mapped(other, info.paddr, PAGE_SIZE, 0);
    file.write_at(0, b"newer").unwrap();
    reader.on_unmapped(other, PAGE_SIZE);

    assert_eq!(cached(), Some(page));
    let mut bytes = [0; 8];
    file.read_at(0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"newerAAA");

    drop(reader);
    file.on_unmapped(shared, PAGE_SIZE);
    drop(file);
    PageCacheManager::global().invalidate(cache_id);
}

/// The last page has contents even if its first access is past the end.
#[test_case]
fn a_first_access_past_the_end_loads_the_contents_before_it() {
    let (_device, fs, node) = create_writeback_test_file();
    fs.write_block_cached(300, &vec![b'A'; 1024]).unwrap();
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    let file = fs.open(&node, 0).unwrap();
    let address = 0x40_0000;
    file.on_mapped(address, 0, PAGE_SIZE, 0);
    file.resolve_fault(
        &AccessKind {
            op: AccessOp::Load,
            vaddr: address + 200,
            size: None,
        },
        0,
        address,
    )
    .unwrap();
    let mut bytes = [0; 80];
    assert_eq!(file.read_at(0, &mut bytes).unwrap(), 64);
    assert!(bytes[..64].iter().all(|byte| *byte == b'A'));

    file.on_unmapped(address, PAGE_SIZE);
    drop(file);
    PageCacheManager::global().invalidate(cache_id);
}
