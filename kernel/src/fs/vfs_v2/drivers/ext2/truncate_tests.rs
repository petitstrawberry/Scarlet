use super::*;
use crate::environment::PAGE_SIZE;
use crate::fs::vfs_v2::cache::CacheId;
use crate::mem::page_cache::PageCacheManager;

pub(super) fn configure_free_blocks(fs: &Ext2FileSystem, first: u32, count: u16) {
    let mut descriptors = vec![0; 1024];
    descriptors[0..4].copy_from_slice(&3_u32.to_le_bytes());
    descriptors[4..8].copy_from_slice(&4_u32.to_le_bytes());
    descriptors[8..12].copy_from_slice(&5_u32.to_le_bytes());
    descriptors[12..14].copy_from_slice(&count.to_le_bytes());
    fs.write_block_cached(2, &descriptors).unwrap();
    let mut bitmap = vec![0xff; 1024];
    for block in first..first + u32::from(count) {
        let bit = (block - 1) as usize;
        bitmap[bit / 8] &= !(1 << (bit % 8));
    }
    fs.write_block_cached(3, &bitmap).unwrap();
    fs.write_block_cached(4, &vec![0xff; 1024]).unwrap();
    let mut superblock = fs.read_block_cached(1).unwrap();
    superblock[12..16].copy_from_slice(&u32::from(count).to_le_bytes());
    fs.write_block_cached(1, &superblock).unwrap();
}

#[test_case]
fn ext2_sparse_growth_needs_no_free_blocks_and_clears_raw_eof_tail() {
    let (_device, fs, node) = create_writeback_test_file();
    configure_free_blocks(&fs, 600, 0);
    let before_bitmap = fs.read_block_cached(3).unwrap();
    fs.write_block_cached(300, &vec![b'A'; 1024]).unwrap();
    let file = fs.open(&node, 0).unwrap();
    let duplicate = file.clone();
    let other = fs.open(&node, 0).unwrap();
    file.seek_signed(123, 0).unwrap();
    other.seek_signed(456, 0).unwrap();
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    for size in [32 * 1024 * 1024, u32::MAX as u64] {
        file.truncate(size).unwrap();
        assert_eq!(file.metadata().unwrap().size as u64, size);
        assert_eq!(duplicate.seek_signed(0, 1).unwrap(), 123);
        assert_eq!(other.seek_signed(0, 1).unwrap(), 456);
        let inode = fs.read_inode(11).unwrap();
        assert_eq!(inode.get_blocks(), 2);
        let blocks = inode.block;
        assert_eq!(blocks[0], 300);
        assert!(blocks[1..].iter().all(|block| *block == 0));
        let mut bytes = [1; 8];
        assert_eq!(file.read_at(size - 8, &mut bytes).unwrap(), 8);
        assert_eq!(bytes, [0; 8]);
    }
    let disk = fs.read_block_cached(300).unwrap();
    assert!(disk[..64].iter().all(|byte| *byte == b'A'));
    assert!(disk[64..].iter().all(|byte| *byte == 0));
    assert_eq!(fs.read_block_cached(3).unwrap(), before_bitmap);
    file.truncate(0).unwrap();
    file.truncate(u32::MAX as u64).unwrap();
    drop(duplicate);
    drop(other);
    drop(file);
    PageCacheManager::global().invalidate(cache_id);
    let reopened = fs.open(&node, 0).unwrap();
    let mut bytes = [1; 128];
    assert_eq!(reopened.read_at(0, &mut bytes).unwrap(), bytes.len());
    assert_eq!(bytes, [0; 128]);
    assert_eq!(fs.read_inode(11).unwrap().get_blocks(), 0);
    let mut freed_bitmap = before_bitmap;
    freed_bitmap[299 / 8] &= !(1 << (299 % 8));
    assert_eq!(fs.read_block_cached(3).unwrap(), freed_bitmap);
    drop(reopened);
    PageCacheManager::global().invalidate(cache_id);
}

#[test_case]
fn ext2_clean_uncached_partial_truncate_zeroes_disk_before_regrowth() {
    let (_device, fs, node) = create_writeback_test_file();
    fs.write_block_cached(300, &vec![b'B'; 1024]).unwrap();
    let file = fs.open(&node, 0).unwrap();
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    // No page has been loaded or dirtied when the boundary is shortened.
    file.truncate(13).unwrap();
    file.truncate(1024).unwrap();
    drop(file);
    PageCacheManager::global().invalidate(cache_id);
    let reopened = fs.open(&node, 0).unwrap();
    let mut bytes = [1; 1024];
    assert_eq!(reopened.read_at(0, &mut bytes).unwrap(), bytes.len());
    assert!(bytes[..13].iter().all(|byte| *byte == b'B'));
    assert!(bytes[13..].iter().all(|byte| *byte == 0));
    drop(reopened);
    PageCacheManager::global().invalidate(cache_id);
}

#[test_case]
fn ext2_shrink_prunes_partial_indirect_tree_and_releases_triple_tree() {
    let (device, fs, node) = create_writeback_test_file();
    configure_free_blocks(&fs, 700, 0);
    // Sparse data spans direct, single, double and triple indirect ranges.
    for (table, entries) in [
        (600, vec![(0, 610_u32), (1, 611)]),
        (601, vec![(0, 602)]),
        (602, vec![(0, 612), (1, 613)]),
        (603, vec![(0, 604)]),
        (604, vec![(0, 605)]),
        (605, vec![(0, 614)]),
    ] {
        let mut data = vec![0; 1024];
        for (index, pointer) in entries {
            data[index * 4..index * 4 + 4].copy_from_slice(&pointer.to_le_bytes());
        }
        fs.write_block_cached(table, &data).unwrap();
    }
    fs.write_block_cached(612, &vec![0x6c; 1024]).unwrap();
    let mut inode = fs.read_inode(11).unwrap();
    inode.size = ((12 + 256 + 256 * 256 + 1) * 1024_u32).to_le();
    inode.blocks = 24_u32.to_le(); // six data and six pointer blocks
    inode.block[12] = 600_u32.to_le();
    inode.block[13] = 601_u32.to_le();
    inode.block[14] = 603_u32.to_le();
    fs.write_inode(11, &inode).unwrap();
    let file = fs.open(&node, 0).unwrap();
    file.truncate((268 * 1024 + 17) as u64).unwrap();

    let remounted = Ext2FileSystem::new(device).unwrap();
    let shrunk = remounted.read_inode(11).unwrap();
    assert_eq!(shrunk.get_size(), 268 * 1024 + 17);
    assert_eq!(shrunk.get_blocks(), 14); // four data and three pointer blocks
    assert_eq!(remounted.get_inode_block(&shrunk, 268).unwrap(), 612);
    assert_eq!(remounted.get_inode_block(&shrunk, 269).unwrap(), 0);
    let pointers = shrunk.block;
    assert_eq!(pointers[14], 0);
    let boundary = remounted.read_block_cached(612).unwrap();
    assert!(boundary[..17].iter().all(|byte| *byte == 0x6c));
    assert!(boundary[17..].iter().all(|byte| *byte == 0));
    let bitmap = remounted.read_block_cached(3).unwrap();
    for block in [603, 604, 605, 613, 614] {
        let bit = (block - 1) as usize;
        assert_eq!(bitmap[bit / 8] & (1 << (bit % 8)), 0);
    }
    for block in [300, 600, 601, 602, 610, 611, 612] {
        let bit = (block - 1) as usize;
        assert_ne!(bitmap[bit / 8] & (1 << (bit % 8)), 0);
    }
    file.truncate(12 * 1024).unwrap();
    assert_eq!(fs.read_inode(11).unwrap().get_blocks(), 2);
    file.truncate(0).unwrap();
    assert_eq!(fs.read_inode(11).unwrap().get_blocks(), 0);
    drop(file);
    PageCacheManager::global().invalidate(CacheId::new((fs.fs_id().get() << 32) | 11));
}

#[test_case]
fn ext2_full_content_shrink_releases_disk_allocation() {
    let (device, fs, _) = create_writeback_test_file();
    configure_free_blocks(&fs, 600, 0);
    fs.write_file_content(11, &[]).unwrap();
    let remounted = Ext2FileSystem::new(device).unwrap();
    let inode = remounted.read_inode(11).unwrap();
    assert_eq!(inode.get_size(), 0);
    assert_eq!(inode.get_blocks(), 0);
    let pointers = inode.block;
    assert!(pointers.iter().all(|pointer| *pointer == 0));
    let bitmap = remounted.read_block_cached(3).unwrap();
    assert_eq!(bitmap[299 / 8] & (1 << (299 % 8)), 0);
}

#[test_case]
fn ext2_single_indirect_shrink_regrows_zeroes_after_freed_blocks_are_reused() {
    let (device, fs, node) = create_writeback_test_file();
    configure_free_blocks(&fs, 700, 0);
    let mut inode = fs.read_inode(11).unwrap();
    inode.size = (14 * 1024_u32).to_le();
    inode.blocks = 10_u32.to_le(); // four data blocks plus one indirect table
    inode.block[11] = 611_u32.to_le();
    inode.block[12] = 600_u32.to_le();
    let mut table = vec![0; 1024];
    table[..4].copy_from_slice(&612_u32.to_le_bytes());
    table[4..8].copy_from_slice(&613_u32.to_le_bytes());
    fs.write_block_cached(600, &table).unwrap();
    fs.write_block_cached(612, &vec![b'C'; 1024]).unwrap();
    fs.write_block_cached(613, &vec![b'D'; 1024]).unwrap();
    fs.write_inode(11, &inode).unwrap();
    let file = fs.open(&node, 0).unwrap();
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    let mut bytes = [0; 16];
    assert_eq!(file.read_at(12 * 1024, &mut bytes).unwrap(), 16);
    assert_eq!(bytes, [b'C'; 16]);
    let pinned = PageCacheManager::global().try_pin(cache_id, 3).unwrap();

    // Retain one entry in the single-indirect table, then cross its boundary.
    file.truncate(12 * 1024 + 13).unwrap();
    let partial = fs.read_inode(11).unwrap();
    assert_eq!(partial.get_blocks(), 8);
    assert_eq!(fs.get_inode_block(&partial, 12).unwrap(), 612);
    assert_eq!(fs.get_inode_block(&partial, 13).unwrap(), 0);
    file.truncate(12 * 1024).unwrap();
    assert_eq!(fs.read_inode(11).unwrap().get_blocks(), 4);
    // Reuse both data blocks and the table as another caller's allocation.
    for expected in [600, 612, 613] {
        let block = fs.allocate_block().unwrap();
        assert_eq!(block, expected);
        fs.write_block_cached(block, &vec![0xee; 1024]).unwrap();
    }
    file.truncate(14 * 1024).unwrap();
    assert_eq!(file.read_at(12 * 1024, &mut bytes).unwrap(), 16);
    assert_eq!(bytes, [0; 16]);
    // A cache pin retains its physical page despite disk block reclamation.
    unsafe {
        let page = core::slice::from_raw_parts(
            crate::vm::addr::phys_to_virt(pinned.paddr()) as *const u8,
            PAGE_SIZE,
        );
        assert!(page.iter().all(|byte| *byte == 0));
    }
    drop(pinned);
    drop(file);
    PageCacheManager::global().invalidate(cache_id);
    let remounted = Ext2FileSystem::new(device).unwrap();
    let inode = remounted.read_inode(11).unwrap();
    assert_eq!(inode.get_size(), 14 * 1024);
    assert_eq!(inode.get_blocks(), 4);
    assert_eq!(remounted.get_inode_block(&inode, 12).unwrap(), 0);
    assert_eq!(remounted.get_inode_block(&inode, 13).unwrap(), 0);
    let content = remounted.read_file_content(11, 14 * 1024).unwrap();
    assert!(content[12 * 1024..].iter().all(|byte| *byte == 0));
}

#[test_case]
fn ext2_truncate_flushes_multiple_dirty_batches_with_pins_and_counts_pointer_tables() {
    let (_device, fs, node) = create_writeback_test_file();
    configure_free_blocks(&fs, 600, 200);
    let file = fs.open(&node, 0).unwrap();
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    const PAGES: usize = 96;
    for page in 0..PAGES {
        assert_eq!(
            file.write_at((page * PAGE_SIZE + 11) as u64, &[page as u8 + 1])
                .unwrap(),
            1
        );
    }
    let pinned_first = PageCacheManager::global().try_pin(cache_id, 0).unwrap();
    let pinned_second_batch = PageCacheManager::global().try_pin(cache_id, 64).unwrap();
    let new_size = ((PAGES - 1) * PAGE_SIZE + 12) as u64;
    // Growth still flushes retained dirty data without allocating the gaps.
    file.truncate(new_size + 1).unwrap();
    let inode = fs.read_inode(11).unwrap();
    // 96 data blocks, one single-indirect table, a double root and its leaf.
    assert_eq!(inode.get_blocks(), (PAGES as u32 + 3) * 2);
    let blocks = inode.block;
    assert_ne!(blocks[12], 0);
    assert_ne!(blocks[13], 0);
    assert_eq!(blocks[14], 0);
    for page in [0, 2, 3, 66, 67, 64, 95] {
        let logical = (page * PAGE_SIZE / 1024) as u64;
        let block = fs.get_inode_block(&inode, logical).unwrap();
        assert_ne!(block, 0);
        assert_eq!(fs.read_block_cached(block).unwrap()[11], page as u8 + 1);
        assert_eq!(fs.get_inode_block(&inode, logical + 1).unwrap(), 0);
    }
    unsafe {
        assert_eq!(
            *(crate::vm::addr::phys_to_virt(pinned_first.paddr()) as *const u8).add(11),
            1
        );
        assert_eq!(
            *(crate::vm::addr::phys_to_virt(pinned_second_batch.paddr()) as *const u8).add(11),
            65
        );
    }
    drop(pinned_first);
    drop(pinned_second_batch);
    let mut allocated = Vec::new();
    fs.walk_inode_allocated_blocks(&inode, &mut |_, block, _| {
        allocated.push(block);
        Ok(())
    })
    .unwrap();
    assert_eq!(allocated.len(), PAGES + 3);
    file.truncate(5).unwrap();
    let shrunk = fs.read_inode(11).unwrap();
    assert_eq!(shrunk.get_blocks(), 2);
    let pointers = shrunk.block;
    assert_eq!(pointers[0], 300);
    assert!(pointers[1..].iter().all(|pointer| *pointer == 0));
    let allocation_after_shrink = fs.read_block_cached(3).unwrap();
    for &block in &allocated {
        let bit = (block - 1) as usize;
        assert_eq!(
            allocation_after_shrink[bit / 8] & (1 << (bit % 8)),
            if block == 300 { 1 << (bit % 8) } else { 0 }
        );
    }
    file.truncate(new_size + 1).unwrap();
    assert_eq!(fs.read_block_cached(3).unwrap(), allocation_after_shrink);
    drop(file);
    PageCacheManager::global().invalidate(cache_id);
    let reopened = fs.open(&node, 0).unwrap();
    for page in 0..PAGES {
        let mut bytes = [1; 16];
        assert_eq!(
            reopened
                .read_at((page * PAGE_SIZE) as u64, &mut bytes)
                .unwrap(),
            if page == PAGES - 1 { 13 } else { 16 }
        );
        assert!(
            bytes[..if page == PAGES - 1 { 13 } else { 16 }]
                .iter()
                .all(|byte| *byte == 0)
        );
    }
    drop(reopened);
    PageCacheManager::global().invalidate(cache_id);
    // EOF=0 must also release the surviving first block.
    let file = fs.open(&node, 0).unwrap();
    file.truncate(0).unwrap();
    drop(file);
    PageCacheManager::global().invalidate(cache_id);
    let mut remaining = Vec::new();
    fs.walk_inode_allocated_blocks(&fs.read_inode(11).unwrap(), &mut |_, block, _| {
        remaining.push(block);
        Ok(())
    })
    .unwrap();
    assert!(remaining.is_empty());
    fs.free_inode(11).unwrap();
    let bitmap = fs.read_block_cached(3).unwrap();
    for block in allocated {
        let bit = (block - 1) as usize;
        assert_eq!(bitmap[bit / 8] & (1 << (bit % 8)), 0);
    }
    assert_eq!(fs.read_inode(11).unwrap().get_mode(), 0);
}

#[test_case]
fn ext2_triple_allocation_shares_tables_and_is_fully_released() {
    let (device, fs, node) = create_writeback_test_file();
    configure_free_blocks(&fs, 600, 16);
    let before = fs.read_block_cached(3).unwrap();
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    let triple_start = 12 + 256 + 256 * 256_u64;
    let file = fs.open(&node, 0).unwrap();
    // The last double-indirect block, then two blocks under one triple leaf,
    // one under the next leaf, and one under the next middle table.
    let blocks = [
        triple_start - 4,
        triple_start + 4,
        triple_start + 8,
        triple_start + 256 + 4,
        triple_start + 256 * 256 + 4,
    ];
    for (index, block) in blocks.iter().enumerate() {
        file.write_at(block * 1024, &[index as u8 + 1; 16]).unwrap();
        // Separate flushes must reuse the tables of earlier ones.
        file.sync().unwrap();
    }
    // Double: root and leaf. Triple: root, two middle tables, three leaves.
    let tables = 2 + 1 + 2 + 3;
    let sectors = (1 + blocks.len() as u32 + tables) * 2;
    drop(file);
    PageCacheManager::global().invalidate(cache_id);
    let remounted = Ext2FileSystem::new(device).unwrap();
    let inode = remounted.read_inode(11).unwrap();
    assert_eq!(inode.get_blocks(), sectors);
    assert_eq!(inode.get_size(), blocks[4] * 1024 + 16);
    for (index, block) in blocks.iter().enumerate() {
        let physical = remounted.get_inode_block(&inode, *block).unwrap();
        assert_eq!(
            remounted.read_block_cached(physical).unwrap()[..17],
            [[index as u8 + 1; 16].as_slice(), &[0]].concat()
        );
        assert_eq!(remounted.get_inode_block(&inode, block + 1).unwrap(), 0);
        // The batched lookup crosses table and level boundaries alike.
        let first = block - 5;
        let batch = remounted.get_inode_blocks(&inode, first, 300).unwrap();
        for (offset, found) in batch.iter().enumerate() {
            let single = remounted.get_inode_block(&inode, first + offset as u64);
            assert_eq!(*found, single.unwrap());
        }
    }

    // Drop the last middle table and its leaf, then the whole triple tree.
    let file = fs.open(&node, 0).unwrap();
    file.truncate((triple_start + 256 * 256) * 1024).unwrap();
    assert_eq!(fs.read_inode(11).unwrap().get_blocks(), sectors - 3 * 2);
    file.truncate(triple_start * 1024).unwrap();
    let inode = fs.read_inode(11).unwrap();
    assert_eq!(inode.get_blocks(), 4 * 2);
    let pointers = inode.block;
    assert_eq!(pointers[14], 0);
    file.write_at((triple_start + 4) * 1024, b"again").unwrap();
    drop(file);
    PageCacheManager::global().invalidate(cache_id);
    fs.free_inode(11).unwrap();
    let mut released = before;
    released[299 / 8] &= !(1 << (299 % 8));
    assert_eq!(fs.read_block_cached(3).unwrap(), released);
}
