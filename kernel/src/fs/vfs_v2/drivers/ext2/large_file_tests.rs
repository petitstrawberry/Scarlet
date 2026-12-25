//! Files whose size needs 64 bits. A 32-bit kernel cannot address them.
#![cfg(target_pointer_width = "64")]

use super::*;
use crate::environment::PAGE_SIZE;
use crate::fs::vfs_v2::cache::CacheId;
use crate::mem::page_cache::PageCacheManager;
use crate::object::capability::memory_mapping::{AccessKind, AccessOp};

const GIB: u64 = 1 << 30;

fn large_file_feature(device: &MockBlockDevice) -> bool {
    let results = device.submit_requests(vec![Box::new(BlockIORequest {
        request_type: BlockIORequestType::Read,
        sector: 2,
        sector_count: 2,
        head: 0,
        cylinder: 0,
        buffer: vec![0; 1024],
    })]);
    let superblock = Ext2Superblock::from_bytes(&results[0].request.buffer).unwrap();
    u32::from_le(superblock.feature_ro_compat) & EXT2_FEATURE_RO_COMPAT_LARGE_FILE != 0
}

#[test_case]
fn ext2_only_regular_inodes_keep_the_upper_size_half() {
    let mut inode = Ext2Inode::empty();
    inode.size = 0x4000_0000_u32.to_le();
    inode.dir_acl = 1_u32.to_le();
    inode.mode = (EXT2_S_IFREG | 0o644).to_le();
    assert_eq!(inode.get_size(), 5 * GIB);
    inode.set_size(6 * GIB + 7).unwrap();
    assert_eq!(inode.get_size(), 6 * GIB + 7);
    inode.set_size(7).unwrap();
    let high = inode.dir_acl;
    assert_eq!((inode.get_size(), high), (7, 0));

    inode.mode = (EXT2_S_IFDIR | 0o755).to_le();
    inode.dir_acl = 1_u32.to_le();
    assert_eq!(inode.get_size(), 7);
    assert!(inode.set_size(5 * GIB).is_err());
    inode.set_size(1024).unwrap();
    let acl = inode.dir_acl;
    assert_eq!((inode.get_size(), acl), (1024, 1));
}

#[test_case]
fn ext2_large_file_feature_is_enabled_above_two_gib() {
    let (device, fs, node) = create_writeback_test_file();
    let file = fs.open(&node, 0).unwrap();
    file.truncate(2 * GIB - 1).unwrap();
    assert!(!large_file_feature(&device));
    file.truncate(2 * GIB).unwrap();
    assert!(large_file_feature(&device));
    drop(file);
    PageCacheManager::global().invalidate(CacheId::new((fs.fs_id().get() << 32) | 11));

    // Writeback reaches the boundary without a truncate, too.
    let (device, fs, node) = create_writeback_test_file();
    truncate_tests::configure_free_blocks(&fs, 600, 8);
    let file = fs.open(&node, 0).unwrap();
    file.write_at(2 * GIB, b"x").unwrap();
    file.sync().unwrap();
    assert!(large_file_feature(&device));
    drop(file);
    PageCacheManager::global().invalidate(CacheId::new((fs.fs_id().get() << 32) | 11));
}

#[test_case]
fn ext2_writes_reads_and_truncates_across_four_gib() {
    use crate::object::capability::file::SeekFrom;

    let (device, fs, node) = create_writeback_test_file();
    truncate_tests::configure_free_blocks(&fs, 600, 16);
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    let file = fs.open(&node, 0).unwrap();
    // The stream cursor and the positioned write both cross 32 bits.
    file.seek(SeekFrom::Start(4 * GIB - 4)).unwrap();
    assert_eq!(file.write(b"boundary").unwrap(), 8);
    file.write_at(5 * GIB, b"end").unwrap();
    file.sync().unwrap();
    drop(file);
    PageCacheManager::global().invalidate(cache_id);

    let remounted = Ext2FileSystem::new(device).unwrap();
    let inode = remounted.read_inode(11).unwrap();
    assert_eq!(inode.get_size(), 5 * GIB + 3);
    // Four data blocks, the triple root, and two middle tables with a leaf each.
    assert_eq!(inode.get_blocks(), 9 * 2);
    assert_eq!(allocated_blocks(&remounted, &inode), 9);

    let file = fs.open(&node, 0).unwrap();
    assert_eq!(node.metadata().unwrap().size as u64, 5 * GIB + 3);
    assert_eq!(file.metadata().unwrap().size as u64, 5 * GIB + 3);
    assert_eq!(file.seek(SeekFrom::End(-3)).unwrap(), 5 * GIB);
    let mut bytes = [0; 8];
    assert_eq!(file.read(&mut bytes).unwrap(), 3);
    assert_eq!(&bytes[..3], b"end");
    assert_eq!(file.read_at(4 * GIB - 4, &mut bytes).unwrap(), 8);
    assert_eq!(&bytes, b"boundary");
    // A file offset truncated to 32 bits would find this block's data.
    assert_eq!(file.read_at(GIB, &mut bytes).unwrap(), 8);
    assert_eq!(bytes, [0; 8]);

    // A shared mapping past 4 GiB finds its page and the end of the file.
    let mapping = 0x1000_0000;
    let offset = (5 * GIB) as usize;
    file.get_mapping_info_with(offset, PAGE_SIZE, true).unwrap();
    assert!(
        file.get_mapping_info_with(offset + PAGE_SIZE, PAGE_SIZE, true)
            .is_err()
    );
    file.on_mapped(mapping, 0, PAGE_SIZE, offset);
    let access = AccessKind {
        op: AccessOp::Load,
        vaddr: mapping,
        size: None,
    };
    let page = file.resolve_fault(&access, 0, mapping).unwrap();
    let mapped = unsafe {
        core::slice::from_raw_parts(
            crate::vm::addr::phys_to_virt(page.paddr_page_base) as *const u8,
            4,
        )
    };
    assert_eq!(mapped, b"end\0");

    // Shrink inside the upper half, then below it; both halves must follow.
    file.truncate(4 * GIB + 2).unwrap();
    assert_eq!(fs.read_inode(11).unwrap().get_size(), 4 * GIB + 2);
    file.truncate(5 * GIB).unwrap();
    assert_eq!(file.read_at(4 * GIB - 4, &mut bytes).unwrap(), 8);
    assert_eq!(&bytes, b"bounda\0\0");
    file.truncate(3).unwrap();
    let inode = fs.read_inode(11).unwrap();
    let high = inode.dir_acl;
    assert_eq!((inode.get_size(), high, inode.get_blocks()), (3, 0, 2));
    drop(file);
    PageCacheManager::global().invalidate(cache_id);
}

/// Blocks reachable from the inode, pointer tables included.
fn allocated_blocks(fs: &Ext2FileSystem, inode: &Ext2Inode) -> u32 {
    let mut blocks = 0;
    fs.walk_inode_allocated_blocks(inode, &mut |_, _, _| {
        blocks += 1;
        Ok(())
    })
    .unwrap();
    blocks
}

#[test_case]
fn ext2_maximum_size_cannot_overflow_the_sector_count() {
    let (_device, fs, _) = create_writeback_test_file();
    // 1 KiB blocks are limited by the pointer tree.
    let tree = 12 + 256 + 256 * 256 + 256 * 256 * 256_u64;
    assert_eq!(fs.max_file_size(), tree * 1024);
    assert!(fs.check_file_size(fs.max_file_size()).is_ok());
    assert!(fs.check_file_size(fs.max_file_size() + 1).is_err());
    drop(fs);

    // 4 KiB blocks are limited by the 32-bit sector count, near 2 TiB.
    let fs = open_test_image();
    let blocks = fs.max_file_size() / 4096;
    let triple = blocks - 12 - 1024 - 1024 * 1024;
    let tables = 1 + 1025 + 1 + triple.div_ceil(1024) + triple.div_ceil(1024 * 1024);
    assert!((blocks + tables + 1) * 8 <= u64::from(u32::MAX));
    assert!(fs.max_file_size() > 2040 * GIB);
}

/// tools/test_x86_64.sh attaches the ext2 image as the third PCI disk.
#[cfg(target_arch = "x86_64")]
fn open_test_image() -> Arc<Ext2FileSystem> {
    let device = DeviceManager::get_manager()
        .get_device_by_name("vblk2")
        .unwrap();
    Ext2FileSystem::new(device.into_block_device().unwrap()).unwrap()
}

#[cfg(not(target_arch = "x86_64"))]
fn open_test_image() -> Arc<Ext2FileSystem> {
    Ext2FileSystem::new(Arc::new(VirtioBlockDevice::new(map_ext2_blk()))).unwrap()
}

/// Uses the 5 GiB sparse file that tools/create-ext2-image.sh makes with
/// debugfs. The files left behind are for the e2fsck run after the tests.
#[test_case]
fn ext2_virtio_blk_debugfs_sparse_file_beyond_four_gib() {
    use crate::object::capability::file::SeekFrom;

    const SIZE: u64 = 5 * GIB;
    const PAST_4_GIB: u64 = 4_831_838_308;
    let fs = open_test_image();
    let root = fs.root_node();
    let name = String::from("sparse-5g.img");
    let node = fs.lookup(&root, &name).unwrap();
    assert_eq!(node.metadata().unwrap().size as u64, SIZE);

    let directory = fs.open(&root, 0).unwrap();
    let mut listed = None;
    let mut raw = vec![0; core::mem::size_of::<crate::fs::DirectoryEntry>()];
    while directory.read(&mut raw).unwrap() != 0 {
        let entry = crate::fs::DirectoryEntry::parse(&raw).unwrap();
        if entry.name_str() == Ok(name.as_str()) {
            listed = Some(entry.size);
        }
    }
    assert_eq!(listed, Some(SIZE));
    drop(directory);

    let file = fs.open(&node, 0).unwrap();
    assert_eq!(file.seek(SeekFrom::End(0)).unwrap(), SIZE);
    let mut bytes = [0; 10];
    for (offset, expected) in [
        (0, b"sparse sta"),
        (PAST_4_GIB, b"past 4 GiB"),
        (SIZE - 10, b"sparse end"),
        (GIB - 10, &[0; 10]),
    ] {
        assert_eq!(file.read_at(offset, &mut bytes).unwrap(), 10);
        assert_eq!(&bytes, expected);
    }
    assert_eq!(file.read_at(SIZE - 3, &mut bytes).unwrap(), 3);
    assert_eq!(file.read_at(SIZE, &mut bytes).unwrap(), 0);

    // Overwrite, fill a hole, and extend past the original end.
    file.write_at(PAST_4_GIB, b"PAST").unwrap();
    file.write_at(4 * GIB + 8192, b"hole").unwrap();
    file.write_at(6 * GIB, b"extended").unwrap();
    file.sync().unwrap();
    drop(file);
    drop(node);
    let cache_id = |fs: &Ext2FileSystem, node: &Arc<dyn VfsNode>| {
        CacheId::new((fs.fs_id().get() << 32) | node.id())
    };

    let fs = open_test_image();
    let node = fs.lookup(&fs.root_node(), &name).unwrap();
    let file = fs.open(&node, 0).unwrap();
    assert_eq!(file.metadata().unwrap().size as u64, 6 * GIB + 8);
    for (offset, expected) in [
        (PAST_4_GIB, b"PAST 4 GiB"),
        (4 * GIB + 8192, b"hole\0\0\0\0\0\0"),
        (SIZE - 10, b"sparse end"),
    ] {
        assert_eq!(file.read_at(offset, &mut bytes).unwrap(), 10);
        assert_eq!(&bytes, expected);
    }
    // Shrink within the triple indirect range, leaving a file over 4 GiB.
    file.truncate(PAST_4_GIB + 4).unwrap();
    let inode_number = node.id() as u32;
    let inode = fs.read_inode(inode_number).unwrap();
    assert_eq!(inode.get_size(), PAST_4_GIB + 4);
    assert_eq!(inode.get_blocks() / 8, allocated_blocks(&fs, &inode));
    drop(file);
    PageCacheManager::global().invalidate(cache_id(&fs, &node));

    // A second file, written and removed by Scarlet, must return every block.
    let root = fs.root_node();
    let free_blocks =
        |fs: &Ext2FileSystem| fs.read_group_descriptor(0).unwrap().get_free_blocks_count();
    let before = free_blocks(&fs);
    let name = String::from("large-removed.img");
    let node = fs
        .create(&root, &name, FileType::RegularFile, 0o644)
        .unwrap();
    let file = fs.open(&node, 0).unwrap();
    file.write_at(7 * GIB, &[0x5a; 8192]).unwrap();
    file.sync().unwrap();
    // Two data blocks, and three levels of pointer tables.
    assert_eq!(free_blocks(&fs), before - 5);
    drop(file);
    fs.remove(&root, &name).unwrap();
    drop(node);
    fs.reclaim_unlinked_inodes().unwrap();
    assert_eq!(free_blocks(&fs), before);
}
