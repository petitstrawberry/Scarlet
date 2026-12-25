//! ext2 Filesystem Tests
//!
//! This module contains comprehensive tests for the ext2 filesystem implementation,
//! using both MockBlockDevice for unit tests and virtio-blk for integration tests.

use core::panic;

use crate::{
    device::block::{
        mockblk::MockBlockDevice,
        request::{BlockIORequest, BlockIORequestType},
    },
    drivers::block::virtio_blk::VirtioBlockDevice,
    fs::{
        FileSystemError, FileSystemErrorKind, FileSystemType, FileType, SocketFileInfo,
        get_fs_driver_manager,
    },
    object::capability::StreamOps,
    println,
};
use alloc::{format, string::ToString, sync::Arc, vec, vec::Vec};

use super::*;

#[cfg(target_arch = "riscv64")]
fn map_ext2_blk() -> usize {
    crate::vm::ioremap(0x10006000, crate::environment::PAGE_SIZE)
        .expect("ioremap should succeed for ext2 virtio-blk test device")
}

/// tools/test_aarch64.sh attaches the ext2 image to virtio-mmio-bus.2.
#[cfg(target_arch = "aarch64")]
fn map_ext2_blk() -> usize {
    crate::vm::ioremap(0x0a00_0000, crate::environment::PAGE_SIZE)
        .expect("ioremap should succeed for ext2 virtio-blk test device")
        + 2 * 0x200
}

#[test_case]
fn test_ext2_driver_registration() {
    let fs_driver_manager = get_fs_driver_manager();
    let driver_type = fs_driver_manager.get_driver_type("ext2");
    assert_eq!(driver_type, Some(FileSystemType::Block));
}

#[test_case]
fn test_ext2_mockdevice_basic_creation() {
    let fs_driver_manager = get_fs_driver_manager();

    // Create a test ext2 device with proper structure
    let mock_device = create_test_ext2_device();
    let block_device_arc = Arc::new(mock_device);

    // Try to create ext2 filesystem from the mock device
    match fs_driver_manager.create_from_block("ext2", block_device_arc, 512) {
        Ok(fs) => {
            // println!("[Test] Successfully created ext2 filesystem from mock device");

            // Get the root node
            let _root_node = fs.root_node();
            // println!("[Test] Got root node with ID: {}", root_node.id());

            // Test basic filesystem operations
            assert_eq!(fs.name(), "ext2");
        }
        Err(e) => {
            // Expected failure case during early execution - keep error logs visible (do not suppress)
            println!(
                "[Test] Failed to create ext2 filesystem from mock device: {:?}",
                e
            );
            println!(
                "[Test] This is expected since our mock device doesn't have proper ext2 structure"
            );
            assert!(
                e.kind == FileSystemErrorKind::IoError
                    || e.kind == FileSystemErrorKind::InvalidData
            );
        }
    }
}

#[test_case]
fn test_ext2_mockdevice_directory_operations() {
    let fs_driver_manager = get_fs_driver_manager();

    // Create a more complete test ext2 device
    let mock_device = create_test_ext2_device_with_files();
    let block_device_arc = Arc::new(mock_device);

    match fs_driver_manager.create_from_block("ext2", block_device_arc, 512) {
        Ok(fs) => {
            // println!("[Test] Successfully created ext2 filesystem with files");

            // Get the root node
            let root_node = fs.root_node();

            // Test directory reading
            match fs.readdir(&root_node) {
                Ok(entries) => {
                    // println!("[Test] Root directory contains {} entries", entries.len());
                    for _entry in &entries {
                        // println!("[Test] Found entry: {} (type: {:?})", entry.name, entry.file_type);
                    }
                }
                Err(_e) => {
                    // println!("[Test] Failed to read directory: {:?}", e);
                }
            }
        }
        Err(_e) => {
            // println!("[Test] Expected failure for mock device: {:?}", e);
            // Expected to fail since our mock device structure is incomplete
        }
    }
}

#[test_case]
fn test_ext2_superblock_parsing() {
    use super::structures::*;

    // println!("[Test] Starting ext2 superblock parsing test");

    // Create a minimal valid ext2 superblock
    let mut superblock_data = vec![0u8; 1024]; // Standard ext2 superblock size

    // println!("[Test] Created superblock data buffer of size {}", superblock_data.len());

    // Fill in essential superblock fields manually
    // Magic at offset 56 (0x38)
    superblock_data[56] = (EXT2_SUPER_MAGIC & 0xFF) as u8;
    superblock_data[57] = ((EXT2_SUPER_MAGIC >> 8) & 0xFF) as u8;

    // println!("[Test] Set magic bytes to {:02x} {:02x}", superblock_data[56], superblock_data[57]);

    // blocks_count at offset 4
    superblock_data[4] = 0x00;
    superblock_data[5] = 0x20;
    superblock_data[6] = 0x00;
    superblock_data[7] = 0x00; // 8192

    // inodes_count at offset 0
    superblock_data[0] = 0x00;
    superblock_data[1] = 0x08;
    superblock_data[2] = 0x00;
    superblock_data[3] = 0x00; // 2048

    // Set block size field (log_block_size at offset 24)
    superblock_data[24] = 0x00;
    superblock_data[25] = 0x00;
    superblock_data[26] = 0x00;
    superblock_data[27] = 0x00; // log_block_size = 0 -> block_size = 1024

    // Test that the magic bytes are set correctly
    let magic_from_bytes = u16::from_le_bytes([superblock_data[56], superblock_data[57]]);
    // println!("[Test] Magic bytes from data: {:04x}, Expected: {:04x}", magic_from_bytes, EXT2_SUPER_MAGIC);
    // println!("[Test] Raw bytes at 56-57: {:02x} {:02x}", superblock_data[56], superblock_data[57]);
    assert_eq!(
        magic_from_bytes, EXT2_SUPER_MAGIC,
        "Magic bytes should be set correctly"
    );

    // Test superblock parsing
    let result = Ext2Superblock::from_bytes(&superblock_data);
    if result.is_err() {
        println!(
            "[Test] Superblock parsing failed: {:?}",
            result.as_ref().err()
        );
        println!(
            "[Test] Magic bytes at 56-57: {:02x} {:02x}",
            superblock_data[56], superblock_data[57]
        );
        println!("[Test] Expected magic: {:04x}", EXT2_SUPER_MAGIC);

        // Let's also check a few more bytes to see what's going on
        println!("[Test] First 16 bytes: {:02x?}", &superblock_data[0..16]);
        println!(
            "[Test] Bytes around magic (52-60): {:02x?}",
            &superblock_data[52..60]
        );
    }
    assert!(result.is_ok(), "Should be able to parse valid superblock");

    let superblock = result.unwrap();
    let magic = u16::from_le(superblock.magic);
    let blocks_count = superblock.get_blocks_count();
    let inodes_count = superblock.get_inodes_count();
    assert_eq!(magic, EXT2_SUPER_MAGIC);
    assert_eq!(blocks_count, 8192);
    assert_eq!(inodes_count, 2048);

    // println!("[Test] ✓ ext2 superblock parsing test passed");
}

#[test_case]
fn test_ext2_inode_parsing() {
    use super::structures::*;

    // Create a test inode
    let mut inode_data = vec![0u8; 128];

    // mode at offset 0
    inode_data[0] = 0x44; // 0x8044 = EXT2_S_IFREG | 0o644
    inode_data[1] = 0x81;

    // size at offset 4
    inode_data[4] = 0x00;
    inode_data[5] = 0x04;
    inode_data[6] = 0x00;
    inode_data[7] = 0x00; // 1024

    // links_count at offset 26
    inode_data[26] = 0x01;
    inode_data[27] = 0x00; // 1

    // Test inode parsing
    let result = Ext2Inode::from_bytes(&inode_data);
    assert!(result.is_ok(), "Should be able to parse valid inode");

    let inode = result.unwrap();
    let mode = inode.get_mode();
    let size = inode.get_size();
    let links_count = inode.links_count;
    assert_eq!(mode & EXT2_S_IFMT, EXT2_S_IFREG);
    assert_eq!(size, 1024);
    assert_eq!(links_count, 1);

    // println!("[Test] ✓ ext2 inode parsing test passed");
}

#[test_case]
fn test_ext2_directory_entry_parsing() {
    use super::structures::*;

    // Create a test directory entry
    let name = "test.txt";
    let mut entry_data = vec![0u8; 8 + name.len()];

    // Set up directory entry header
    entry_data[0..4].copy_from_slice(&12u32.to_le_bytes()); // inode
    entry_data[4..6].copy_from_slice(&(8 + name.len() as u16).to_le_bytes()); // rec_len
    entry_data[6] = name.len() as u8; // name_len
    entry_data[7] = 1; // file_type (regular file)

    // Copy name
    entry_data[8..8 + name.len()].copy_from_slice(name.as_bytes());

    // Test directory entry parsing
    let result = Ext2DirectoryEntry::from_bytes(&entry_data);
    assert!(
        result.is_ok(),
        "Should be able to parse valid directory entry"
    );

    let entry = result.unwrap();
    let inode = entry.entry.get_inode();
    let name_len = entry.entry.get_name_len();
    let name = &entry.name;
    assert_eq!(inode, 12);
    assert_eq!(name_len, name.len() as u8);
    assert_eq!(name, "test.txt");

    // println!("[Test] ✓ ext2 directory entry parsing test passed");
}

#[test_case]
fn test_ext2_block_group_descriptor_parsing() {
    use super::structures::*;

    // Create a test block group descriptor
    let mut bgd_data = vec![0u8; 32];

    // block_bitmap at offset 0
    bgd_data[0] = 0x03;
    bgd_data[1] = 0x00;
    bgd_data[2] = 0x00;
    bgd_data[3] = 0x00; // 3

    // inode_bitmap at offset 4
    bgd_data[4] = 0x04;
    bgd_data[5] = 0x00;
    bgd_data[6] = 0x00;
    bgd_data[7] = 0x00; // 4

    // inode_table at offset 8
    bgd_data[8] = 0x05;
    bgd_data[9] = 0x00;
    bgd_data[10] = 0x00;
    bgd_data[11] = 0x00; // 5

    // free_blocks_count at offset 12
    bgd_data[12] = 0xE8;
    bgd_data[13] = 0x03; // 1000

    // Test BGD parsing
    let result = Ext2BlockGroupDescriptor::from_bytes(&bgd_data);
    assert!(
        result.is_ok(),
        "Should be able to parse valid block group descriptor"
    );

    let bgd = result.unwrap();
    let block_bitmap = bgd.block_bitmap;
    let inode_bitmap = bgd.get_inode_bitmap();
    let inode_table = bgd.get_inode_table();
    let free_blocks_count = bgd.free_blocks_count;
    assert_eq!(block_bitmap, 3);
    assert_eq!(inode_bitmap, 4);
    assert_eq!(inode_table, 5);
    assert_eq!(free_blocks_count, 1000);

    // println!("[Test] ✓ ext2 block group descriptor parsing test passed");
}

#[test_case]
fn test_ext2_node_creation() {
    use super::node::*;
    use crate::fs::FileType;

    // Test creating various types of nodes
    let file_node = Ext2Node::new(12, FileType::RegularFile, 100);
    assert_eq!(file_node.inode_number(), 12);
    assert_eq!(file_node.id(), 100);
    assert_eq!(file_node.file_type().unwrap(), FileType::RegularFile);

    let dir_node = Ext2Node::new(2, FileType::Directory, 1);
    assert_eq!(dir_node.inode_number(), 2);
    assert_eq!(dir_node.id(), 1);
    assert_eq!(dir_node.file_type().unwrap(), FileType::Directory);

    // println!("[Test] ✓ ext2 node creation test passed");
}

#[test_case]
fn test_ext2_file_object_operations() {
    use super::node::*;
    // use crate::fs::SeekFrom; // disabled because unused
    use crate::object::capability::StreamOps;

    // Create a file object
    let file_obj = Ext2FileObject::new(12, 100);
    assert_eq!(file_obj.file_id(), 100);

    // Test seek operations
    let seek_result = file_obj.seek(crate::fs::SeekFrom::Start(0));
    assert!(seek_result.is_ok(), "Should be able to seek to start");
    assert_eq!(seek_result.unwrap(), 0);

    let seek_result = file_obj.seek(crate::fs::SeekFrom::Current(10));
    assert!(seek_result.is_ok(), "Should be able to seek current");
    assert_eq!(seek_result.unwrap(), 10);

    // Seeking from EOF still requires a filesystem. A failed lookup must leave
    // the legacy detached cursor usable and unchanged.
    assert!(file_obj.seek(crate::fs::SeekFrom::End(0)).is_err());
    assert_eq!(file_obj.seek(crate::fs::SeekFrom::Current(0)).unwrap(), 10);
    assert_eq!(file_obj.seek(crate::fs::SeekFrom::Start(3)).unwrap(), 3);

    // Test read (should fail gracefully since no filesystem is set)
    let mut buffer = vec![0u8; 100];
    let read_result = file_obj.read(&mut buffer);
    // Read should fail since no filesystem reference is set, but should not panic
    assert!(
        read_result.is_err(),
        "Read should error when no filesystem is set"
    );

    // println!("[Test] ✓ ext2 file object operations test passed");
}

#[test_case]
fn test_ext2_directory_size_and_metadata_follow_cached_writes() {
    use crate::fs::vfs_v2::cache::CacheId;
    use crate::fs::{DirectoryEntry, SeekFrom};
    use crate::mem::page_cache::PageCacheManager;

    let fs = Ext2FileSystem::new(Arc::new(create_test_ext2_device())).unwrap();
    let mut directory_inode = Ext2Inode::empty();
    directory_inode.mode = (EXT2_S_IFDIR | 0o755).to_le();
    directory_inode.size = 1024_u32.to_le();
    directory_inode.block[0] = 16_u32.to_le();
    fs.inode_cache
        .write()
        .insert(EXT2_ROOT_INO, directory_inode);

    let mut file_inode = Ext2Inode::empty();
    file_inode.mode = (EXT2_S_IFREG | 0o644).to_le();
    file_inode.size = 123_u32.to_le();
    file_inode.atime = 100_u32.to_le();
    file_inode.mtime = 101_u32.to_le();
    file_inode.ctime = 101_u32.to_le();
    file_inode.links_count = 1_u16.to_le();
    fs.inode_cache.write().insert(11, file_inode);

    let mut directory_block = vec![0; 1024];
    directory_block[..4].copy_from_slice(&11_u32.to_le_bytes());
    directory_block[4..6].copy_from_slice(&1024_u16.to_le_bytes());
    directory_block[6] = 4;
    directory_block[7] = 1; // EXT2_FT_REG_FILE
    directory_block[8..12].copy_from_slice(b"file");
    fs.block_cache.write().insert(16, directory_block);

    let directory = fs.open(&fs.root_node(), 0).unwrap();
    let mut buffer = [0; core::mem::size_of::<DirectoryEntry>()];
    assert_eq!(directory.read(&mut buffer).unwrap(), buffer.len());
    assert_eq!(u64::from_ne_bytes(buffer[8..16].try_into().unwrap()), 123);

    let file = fs.lookup(&fs.root_node(), &"file".to_string()).unwrap();
    assert_eq!(file.metadata().unwrap().modified_time, 101);
    assert_eq!(file.metadata().unwrap().accessed_time, 100);
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    PageCacheManager::global().record_object_write(cache_id, 200, 123, Some(102));

    // The parent directory has not changed; the cached listing must still
    // return the child's current size, including unflushed writes.
    directory.seek(SeekFrom::Start(0)).unwrap();
    assert_eq!(directory.read(&mut buffer).unwrap(), buffer.len());
    assert_eq!(u64::from_ne_bytes(buffer[8..16].try_into().unwrap()), 200);
    assert_eq!(file.metadata().unwrap().size, 200);
    assert_eq!(file.metadata().unwrap().modified_time, 102);
    let opened_file = fs.open(&file, 0).unwrap();
    assert_eq!(opened_file.metadata().unwrap().size, 200);
    assert_eq!(opened_file.metadata().unwrap().modified_time, 102);

    PageCacheManager::global().invalidate(cache_id);
}

fn create_writeback_test_file() -> (Arc<MockBlockDevice>, Arc<Ext2FileSystem>, Arc<dyn VfsNode>) {
    let device = Arc::new(create_test_ext2_device());
    // The minimal fixture supplies the superblock; locate this test's inode
    // table so writeback cannot accidentally overwrite the superblock.
    let mut descriptors = vec![0; 1024];
    descriptors[..4].copy_from_slice(&3_u32.to_le_bytes());
    descriptors[4..8].copy_from_slice(&4_u32.to_le_bytes());
    descriptors[8..12].copy_from_slice(&5_u32.to_le_bytes());
    let results = device.submit_requests(vec![Box::new(BlockIORequest {
        request_type: BlockIORequestType::Write,
        sector: 4,
        sector_count: 2,
        head: 0,
        cylinder: 0,
        buffer: descriptors,
    })]);
    assert!(results[0].result.is_ok());
    let fs = Ext2FileSystem::new(device.clone()).unwrap();
    // Truncate now returns discarded blocks to this allocation map. Start
    // full; individual tests explicitly provide any additional free space.
    fs.write_block_cached(3, &vec![0xff; 1024]).unwrap();
    fs.write_block_cached(4, &vec![0xff; 1024]).unwrap();
    let mut inode = Ext2Inode::empty();
    inode.mode = (EXT2_S_IFREG | 0o644).to_le();
    inode.size = 64_u32.to_le();
    inode.ctime = 222_u32.to_le();
    // Reuse one allocated block to avoid depending on allocator bitmaps in
    // this focused writeback test. Block 300 is beyond the inode table.
    inode.block[0] = 300_u32.to_le();
    inode.blocks = 2_u32.to_le();
    fs.inode_cache.write().insert(11, inode);
    let node = Arc::new(Ext2Node::new(11, FileType::RegularFile, 11));
    node.set_filesystem(Arc::downgrade(
        &(fs.clone() as Arc<dyn FileSystemOperations>),
    ));
    let node: Arc<dyn VfsNode> = node;
    (device, fs, node)
}

#[test_case]
fn test_ext2_sync_through_second_handle_persists_shared_writes_and_times() {
    use crate::fs::FileTimeUpdate;
    use crate::fs::vfs_v2::cache::CacheId;
    use crate::mem::page_cache::PageCacheManager;

    let (device, fs, node) = create_writeback_test_file();
    let writer = fs.open(&node, 0).unwrap();
    let syncing_handle = fs.open(&node, 0).unwrap();
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    let cache = PageCacheManager::global();
    let contents = b"shared inode fsync";

    assert_eq!(writer.write_at(0, contents).unwrap(), contents.len());
    assert!(cache.has_dirty_pages(cache_id));
    node.set_times(FileTimeUpdate {
        accessed: None,
        modified: Some(7),
    })
    .unwrap();
    let changed_time = fs.read_inode(11).unwrap().get_ctime() as u64;
    assert_eq!(writer.metadata().unwrap().created_time, changed_time);

    syncing_handle.sync().unwrap();
    // Keep the writer alive until after this assertion: dropping it first
    // would flush its private dirty flag and conceal the fsync regression.
    assert!(!cache.has_dirty_pages(cache_id));
    let persisted = fs.read_inode(11).unwrap();
    assert_eq!(persisted.get_mtime(), 7);
    assert_eq!(persisted.get_ctime() as u64, changed_time);
    assert_eq!(node.metadata().unwrap().created_time, changed_time);
    let result = device.submit_requests(vec![Box::new(BlockIORequest {
        request_type: BlockIORequestType::Read,
        sector: 600,
        sector_count: 2,
        head: 0,
        cylinder: 0,
        buffer: vec![0; 1024],
    })]);
    assert!(result[0].result.is_ok());
    assert_eq!(&result[0].request.buffer[..contents.len()], contents);

    drop(syncing_handle);
    drop(writer);
    cache.invalidate(cache_id);
}

#[test_case]
fn test_ext2_write_publication_excludes_second_handle_writeback() {
    use crate::fs::SeekFrom;
    use crate::fs::vfs_v2::cache::CacheId;
    use crate::mem::page_cache::PageCacheManager;
    use core::sync::atomic::{AtomicUsize, Ordering};

    static OBSERVED_WRITES: AtomicUsize = AtomicUsize::new(0);
    fn before_publish(fs: &Ext2FileSystem, inode: u32, write_end: usize) {
        let cache_id = CacheId::new((fs.fs_id().get() << 32) | u64::from(inode));
        let cache = PageCacheManager::global();
        // This is the former loss window: pages are dirty and unpinned, but
        // the larger size is not visible yet. A second handle must be unable
        // to snapshot that old size and clear these pages during writeback.
        assert!(cache.has_dirty_pages(cache_id));
        let published_size = cache
            .cached_object_size(cache_id)
            .unwrap_or_else(|| fs.read_inode(inode).unwrap().get_size() as usize);
        assert!(published_size < write_end);
        assert!(fs.get_inode_lock(inode).try_lock().is_none());
        OBSERVED_WRITES.fetch_add(1, Ordering::SeqCst);
    }

    let (device, fs, node) = create_writeback_test_file();
    let writer = fs.open(&node, 0).unwrap();
    let syncing_handle = fs.open(&node, 0).unwrap();
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    let cache = PageCacheManager::global();
    OBSERVED_WRITES.store(0, Ordering::SeqCst);
    *fs.before_write_publish.lock() = Some(before_publish);
    let positional = b"positional extension";
    let sequential = b"sequential extension";

    assert_eq!(writer.write_at(64, positional).unwrap(), positional.len());
    syncing_handle.sync().unwrap();
    assert_eq!(
        fs.read_inode(11).unwrap().get_size() as usize,
        64 + positional.len()
    );
    writer.seek(SeekFrom::End(0)).unwrap();
    assert_eq!(writer.write(sequential).unwrap(), sequential.len());
    syncing_handle.sync().unwrap();
    *fs.before_write_publish.lock() = None;
    assert_eq!(OBSERVED_WRITES.load(Ordering::SeqCst), 2);
    assert!(!cache.has_dirty_pages(cache_id));
    let end = 64 + positional.len() + sequential.len();
    assert_eq!(fs.read_inode(11).unwrap().get_size() as usize, end);

    let result = device.submit_requests(vec![Box::new(BlockIORequest {
        request_type: BlockIORequestType::Read,
        sector: 600,
        sector_count: 2,
        head: 0,
        cylinder: 0,
        buffer: vec![0; 1024],
    })]);
    assert!(result[0].result.is_ok());
    assert_eq!(
        &result[0].request.buffer[64..64 + positional.len()],
        positional
    );
    assert_eq!(
        &result[0].request.buffer[64 + positional.len()..end],
        sequential
    );

    writer.truncate(8).unwrap();
    syncing_handle.sync().unwrap();
    assert_eq!(fs.read_inode(11).unwrap().get_size(), 8);
    drop(syncing_handle);
    drop(writer);
    cache.invalidate(cache_id);
}

#[test_case]
fn test_ext2_append_tracks_shared_eof_and_honors_inode_exclusion() {
    use crate::fs::vfs_v2::cache::CacheId;
    use crate::mem::page_cache::PageCacheManager;
    use core::sync::atomic::{AtomicUsize, Ordering};

    static OBSERVED_APPENDS: AtomicUsize = AtomicUsize::new(0);
    fn before_publish(fs: &Ext2FileSystem, inode: u32, end: usize) {
        let cache_id = CacheId::new((fs.fs_id().get() << 32) | u64::from(inode));
        let previous = PageCacheManager::global()
            .cached_object_size(cache_id)
            .unwrap_or_else(|| fs.read_inode(inode).unwrap().get_size() as usize);
        assert!(previous < end);
        // A competing append/write/truncate must not acquire the inode before
        // these new pages and their EOF are published together.
        assert!(fs.get_inode_lock(inode).try_lock().is_none());
        OBSERVED_APPENDS.fetch_add(1, Ordering::SeqCst);
    }

    let (_device, fs, node) = create_writeback_test_file();
    let first = fs.open(&node, 0).unwrap();
    let second = fs.open(&node, 0).unwrap();
    let duplicate = first.clone();
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    OBSERVED_APPENDS.store(0, Ordering::SeqCst);
    *fs.before_write_publish.lock() = Some(before_publish);
    assert_eq!(first.append(b"ab").unwrap(), 2);
    assert_eq!(second.append(b"cd").unwrap(), 2);
    first.seek_signed(0, 0).unwrap();
    assert_eq!(duplicate.append(b"ef").unwrap(), 2);
    *fs.before_write_publish.lock() = None;
    assert_eq!(OBSERVED_APPENDS.load(Ordering::SeqCst), 3);
    assert_eq!(first.seek_signed(0, 1).unwrap(), 70);
    assert_eq!(second.seek_signed(0, 1).unwrap(), 68);
    assert_eq!(second.write_at(65, b"B").unwrap(), 1);
    assert_eq!(second.seek_signed(0, 1).unwrap(), 68);
    first.truncate(67).unwrap();
    assert_eq!(second.append(b"gh").unwrap(), 2);
    assert_eq!(second.seek_signed(0, 1).unwrap(), 69);
    first.seek_signed(1, 0).unwrap();
    assert_eq!(first.append(b"").unwrap(), 0);
    assert_eq!(first.seek_signed(0, 1).unwrap(), 1);
    let mut bytes = [0; 8];
    assert_eq!(first.read_at(64, &mut bytes).unwrap(), 5);
    assert_eq!(&bytes[..5], b"aBcgh");
    second.sync().unwrap();
    assert_eq!(fs.read_inode(11).unwrap().get_size(), 69);
    drop(duplicate);
    drop(first);
    drop(second);
    PageCacheManager::global().invalidate(cache_id);
}

#[test_case]
fn test_ext2_signed_seek_checks_range_and_supports_holes() {
    use crate::fs::vfs_v2::cache::CacheId;
    use crate::mem::page_cache::PageCacheManager;
    use crate::object::capability::StreamError;

    let (_device, fs, node) = create_writeback_test_file();
    let file = fs.open(&node, 0).unwrap();
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    assert_eq!(file.seek_signed(67, 0).unwrap(), 67);
    assert!(matches!(
        file.seek_signed(i64::MIN, 1),
        Err(StreamError::InvalidArgument)
    ));
    assert!(matches!(
        file.seek_signed(-68, 1),
        Err(StreamError::InvalidArgument)
    ));
    assert!(matches!(
        file.seek_signed(0, 3),
        Err(StreamError::InvalidArgument)
    ));
    assert_eq!(file.seek_signed(0, 1).unwrap(), 67);
    assert!(matches!(
        file.seek_signed(i64::MAX, 1),
        Err(StreamError::FileSystemError(error)) if error.kind == FileSystemErrorKind::ValueOverflow
    ));
    assert_eq!(file.seek_signed(0, 1).unwrap(), 67);
    assert_eq!(file.write(b"Z").unwrap(), 1);
    assert_eq!(file.seek_signed(-1, 2).unwrap(), 67);
    let mut bytes = [1; 4];
    assert_eq!(file.read_at(64, &mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"\0\0\0Z");
    assert_eq!(file.seek_signed(i64::MAX, 0).unwrap(), i64::MAX as u64);
    assert!(matches!(
        file.seek_signed(1, 1),
        Err(StreamError::FileSystemError(error)) if error.kind == FileSystemErrorKind::ValueOverflow
    ));
    assert_eq!(file.seek_signed(0, 1).unwrap(), i64::MAX as u64);
    drop(file);
    PageCacheManager::global().invalidate(cache_id);
}

#[test_case]
fn test_ext2_truncate_preserves_cursor_and_rejects_huge_sizes_before_mutation() {
    use crate::fs::vfs_v2::cache::CacheId;
    use crate::mem::page_cache::PageCacheManager;
    use crate::object::capability::StreamError;

    let (_device, fs, node) = create_writeback_test_file();
    let file = fs.open(&node, 0).unwrap();
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    file.write_at(0, b"abcdefgh").unwrap();
    file.seek_signed(123, 0).unwrap();
    file.truncate(4).unwrap();
    assert_eq!(file.seek_signed(0, 1).unwrap(), 123);
    file.truncate(8).unwrap();
    assert_eq!(file.seek_signed(0, 1).unwrap(), 123);
    let mut bytes = [1; 8];
    assert_eq!(file.read_at(0, &mut bytes).unwrap(), bytes.len());
    assert_eq!(&bytes, b"abcd\0\0\0\0");
    // 1 KiB blocks: the pointer tree, not the inode's 64-bit size, is the limit.
    let maximum = (12 + 256 + 256 * 256 + 256 * 256 * 256) * 1024_u64;
    for size in [maximum + 1, u64::MAX] {
        assert!(
            matches!(file.truncate(size), Err(StreamError::FileSystemError(error))
            if error.kind == FileSystemErrorKind::ValueOverflow)
        );
    }
    assert!(matches!(file.write_at(maximum, b"X"),
        Err(StreamError::FileSystemError(error))
        if error.kind == FileSystemErrorKind::ValueOverflow));
    assert_eq!(file.metadata().unwrap().size, 8);
    assert_eq!(file.seek_signed(0, 1).unwrap(), 123);
    assert_eq!(file.read_at(0, &mut bytes).unwrap(), bytes.len());
    assert_eq!(&bytes, b"abcd\0\0\0\0");
    drop(file);
    PageCacheManager::global().invalidate(cache_id);
}

#[test_case]
fn test_ext2_truncate_sparse_rewrite_does_not_restore_discarded_disk_data() {
    use crate::environment::PAGE_SIZE;
    use crate::fs::vfs_v2::cache::CacheId;
    use crate::mem::page_cache::PageCacheManager;

    let (_device, fs, node) = create_writeback_test_file();
    // Give the fixture all twelve direct blocks. Truncate releases them, so
    // the sparse rewrite can reuse allocation through the fixture's bitmap.
    let mut inode = fs.read_inode(11).unwrap();
    let mut blocks = inode.block;
    for (index, block) in blocks[..12].iter_mut().enumerate() {
        *block = (300 + index as u32).to_le();
    }
    inode.block = blocks;
    inode.size = (3 * PAGE_SIZE as u32).to_le();
    inode.blocks = 24_u32.to_le();
    fs.write_inode(11, &inode).unwrap();
    let file = fs.open(&node, 0).unwrap();
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    let contents = vec![b'X'; 3 * PAGE_SIZE];
    file.write_at(0, &contents).unwrap();
    file.sync().unwrap();
    file.seek_signed(77, 0).unwrap();
    // A pin held across truncation must still refer to a live, zeroed page.
    let pinned = PageCacheManager::global().try_pin(cache_id, 1).unwrap();
    file.truncate(0).unwrap();
    assert_eq!(file.seek_signed(0, 1).unwrap(), 77);
    unsafe {
        assert_eq!(
            *(crate::vm::addr::phys_to_virt(pinned.paddr()) as *const u8),
            0
        );
    }
    drop(pinned);
    file.write_at((2 * PAGE_SIZE) as u64, b"Z").unwrap();
    file.sync().unwrap();
    drop(file);
    // Force disk reload: cached zeroes alone would hide stale disk blocks.
    PageCacheManager::global().invalidate(cache_id);
    let reopened = fs.open(&node, 0).unwrap();
    let mut gap = [1; PAGE_SIZE];
    assert_eq!(
        reopened.read_at(PAGE_SIZE as u64, &mut gap).unwrap(),
        PAGE_SIZE
    );
    assert!(gap.iter().all(|byte| *byte == 0));
    let mut last = [0];
    assert_eq!(
        reopened.read_at((2 * PAGE_SIZE) as u64, &mut last).unwrap(),
        1
    );
    assert_eq!(last, [b'Z']);
    drop(reopened);
    PageCacheManager::global().invalidate(cache_id);
}

// Helper function to create a mock ext2 device with proper structure
fn create_test_ext2_device() -> MockBlockDevice {
    let sector_size = 512;
    let sector_count = 16384; // 8MB device

    let mock_device = MockBlockDevice::new("mock_ext2", sector_size, sector_count);

    // Create a minimal ext2 superblock in block 1 (sectors 2-3 for 1KB block)
    let mut superblock_data = vec![0u8; 1024];

    // Set up superblock fields manually in byte array
    // Magic at offset 56 (0x38)
    superblock_data[56] = (EXT2_SUPER_MAGIC & 0xFF) as u8;
    superblock_data[57] = ((EXT2_SUPER_MAGIC >> 8) & 0xFF) as u8;

    // blocks_count at offset 4
    superblock_data[4] = 0x00;
    superblock_data[5] = 0x20;
    superblock_data[6] = 0x00;
    superblock_data[7] = 0x00; // 8192

    // inodes_count at offset 0
    superblock_data[0] = 0x00;
    superblock_data[1] = 0x08;
    superblock_data[2] = 0x00;
    superblock_data[3] = 0x00; // 2048

    // log_block_size at offset 24
    superblock_data[24] = 0x00;
    superblock_data[25] = 0x00;
    superblock_data[26] = 0x00;
    superblock_data[27] = 0x00; // 0 = 1KB blocks

    // blocks_per_group at offset 32
    superblock_data[32] = 0x00;
    superblock_data[33] = 0x20;
    superblock_data[34] = 0x00;
    superblock_data[35] = 0x00; // 8192

    // inodes_per_group at offset 40
    superblock_data[40] = 0x00;
    superblock_data[41] = 0x08;
    superblock_data[42] = 0x00;
    superblock_data[43] = 0x00; // 2048

    // inode_size at offset 88
    superblock_data[88] = 0x80;
    superblock_data[89] = 0x00; // 128

    // first_data_block at offset 20
    superblock_data[20] = 0x01;
    superblock_data[21] = 0x00;
    superblock_data[22] = 0x00;
    superblock_data[23] = 0x00; // 1

    // rev_level at offset 76
    superblock_data[76] = 0x01;
    superblock_data[77] = 0x00;
    superblock_data[78] = 0x00;
    superblock_data[79] = 0x00; // 1

    // Write superblock to sectors 2-3 (block 1)
    let superblock_request = Box::new(BlockIORequest {
        request_type: BlockIORequestType::Write,
        sector: 2,
        sector_count: 2,
        head: 0,
        cylinder: 0,
        buffer: superblock_data,
    });

    mock_device.submit_requests(vec![superblock_request]);

    mock_device
}

// Helper function to create a mock ext2 device with files and directories
fn create_test_ext2_device_with_files() -> MockBlockDevice {
    let mock_device = create_test_ext2_device();

    // This would be much more complex in a real implementation
    // For now, just return the basic device
    // TODO: Add proper inode table, directory entries, etc.

    mock_device
}

// Test that verifies ext2 can handle realistic filesystem operations
#[test_case]
fn test_ext2_realistic_operations() {
    // println!("[Test] Running ext2 realistic operations test");

    let fs_driver_manager = get_fs_driver_manager();

    // Create a more realistic ext2 device with proper superblock
    let mock_device = create_test_ext2_device();
    let block_device_arc = Arc::new(mock_device);

    match fs_driver_manager.create_from_block("ext2", block_device_arc, 512) {
        Ok(fs) => {
            // println!("[Test] Successfully created ext2 filesystem");

            // Test root node access
            let root_node = fs.root_node();
            // println!("[Test] Got root node with ID: {}", root_node.id());

            // Test filesystem metadata operations
            assert_eq!(fs.name(), "ext2");

            // Test root directory metadata
            if let Ok(file) = fs.open(&root_node, 0) {
                if let Ok(metadata) = file.metadata() {
                    // println!("[Test] Root directory metadata - size: {}, type: {:?}",
                    //              metadata.size, metadata.file_type);
                    assert_eq!(metadata.file_type, crate::fs::FileType::Directory);
                }
            }

            // println!("[Test] ✓ Realistic ext2 operations test passed!");
        }
        Err(_e) => {
            // println!("[Test] Expected filesystem creation failure for mock device: {:?}", e);
            // This is expected since our mock device doesn't have complete ext2 structure
            assert!(
                _e.kind == FileSystemErrorKind::IoError
                    || _e.kind == FileSystemErrorKind::InvalidData
            );
        }
    }
}

// Test ext2 memory mapping operations
#[test_case]
fn test_ext2_memory_mapping_operations() {
    // println!("[Test] Running ext2 memory mapping operations test");

    let fs_driver_manager = get_fs_driver_manager();
    let mock_device = create_test_ext2_device();
    let block_device_arc = Arc::new(mock_device);

    // Even if filesystem creation fails, we can test the node implementations directly
    match fs_driver_manager.create_from_block("ext2", block_device_arc, 512) {
        Ok(fs) => {
            let root_node = fs.root_node();

            // Test file operations if we can open a file
            if let Ok(file) = fs.open(&root_node, 0) {
                // Test supports_mmap
                assert!(!file.supports_mmap()); // Directory shouldn't support mmap

                // println!("[Test] ✓ Memory mapping capability detection works");
            }
        }
        Err(_) => {
            // println!("[Test] Filesystem creation failed as expected for mock device");
            // This is expected behavior for incomplete mock data
        }
    }

    // println!("[Test] Memory mapping operations test completed");
}

// Test ext2 file content and metadata reading
#[test_case]
fn test_ext2_file_content_and_metadata() {
    // println!("[Test] Running ext2 file content and metadata test");

    let fs_driver_manager = get_fs_driver_manager();
    let mock_device = create_test_ext2_device();
    let block_device_arc = Arc::new(mock_device);

    match fs_driver_manager.create_from_block("ext2", block_device_arc, 512) {
        Ok(fs) => {
            let root_node = fs.root_node();

            // Test file opening and metadata reading
            if let Ok(file) = fs.open(&root_node, 0) {
                // Test metadata operation
                if let Ok(metadata) = file.metadata() {
                    // println!("[Test] Successfully read metadata: size={}, permissions={:?}",
                    //              metadata.size, metadata.permissions);

                    // Verify this is a directory
                    assert_eq!(metadata.file_type, crate::fs::FileType::Directory);
                }

                // Test seek operations
                if let Ok(new_pos) = file.seek(crate::object::capability::file::SeekFrom::Start(0))
                {
                    // println!("[Test] Seek to start: {}", new_pos);
                    assert_eq!(new_pos, 0);
                }
            }

            // println!("[Test] ✓ File content and metadata test passed!");
        }
        Err(_e) => {
            // println!("[Test] Expected filesystem failure: {:?}", e);
            // Expected for mock device without complete ext2 structure
        }
    }

    // println!("[Test] File content and metadata test completed");
}

#[test_case]
fn test_ext2_comprehensive_mock_operations() {
    // println!("[Test] Running comprehensive ext2 mock operations test");

    let fs_driver_manager = get_fs_driver_manager();

    // Create test device
    let mock_device = create_test_ext2_device();
    let block_device_arc = Arc::new(mock_device);

    // Test filesystem creation
    match fs_driver_manager.create_from_block("ext2", block_device_arc, 512) {
        Ok(fs) => {
            // println!("[Test] Successfully created ext2 filesystem");

            // Test root node access
            let _root_node = fs.root_node();
            // println!("[Test] Got root node with ID: {}", root_node.id());

            // Test filesystem name
            assert_eq!(fs.name(), "ext2");
            // println!("[Test] Filesystem name: {}", fs.name());

            // println!("[Test] ✓ All basic ext2 operations completed successfully!");
        }
        Err(_e) => {
            // println!("[Test] Expected filesystem creation failure: {:?}", e);
            // This is expected since our mock device doesn't have complete ext2 structure
            assert!(
                _e.kind == FileSystemErrorKind::IoError
                    || _e.kind == FileSystemErrorKind::InvalidData
            );
        }
    }

    // println!("[Test] Comprehensive ext2 mock operations test completed");
}

// ========== ext2 virtio-blk Integration Tests ==========
// The following tests use the actual virtio-blk device with real ext2 images

#[test_case]
#[cfg(target_arch = "riscv64")]
fn test_ext2_virtio_blk_filesystem() {
    use crate::drivers::block::virtio_blk::VirtioBlockDevice;

    // println!("[Test] Testing ext2 with virtio-blk...");

    // Create a virtio-blk device for testing ext2 image on bus.5
    let base_addr = map_ext2_blk();
    let virtio_device = VirtioBlockDevice::new(base_addr);

    // println!("[Test] Created virtio-blk device: {}", virtio_device.get_disk_name());
    // println!("[Test] Device size: {} bytes", virtio_device.get_disk_size());

    // Register the ext2 driver if not already registered
    let fs_driver_manager = get_fs_driver_manager();
    fs_driver_manager.register_driver(Box::new(super::Ext2Driver));

    // Try to read the boot block to verify device connectivity
    let request = Box::new(crate::device::block::request::BlockIORequest {
        request_type: BlockIORequestType::Read,
        sector: 0, // Read boot block
        sector_count: 1,
        head: 0,
        cylinder: 0,
        buffer: vec![0u8; 1024],
    });

    let results = virtio_device.submit_requests(vec![request]);

    assert_eq!(results.len(), 1);
    let result = &results[0];

    match &result.result {
        Ok(_) => {
            println!("[Test] Successfully read boot sector from virtio-blk device");
            println!(
                "[Test] Boot sector size: {} bytes",
                result.request.buffer.len()
            );

            // Try to create ext2 filesystem from the virtio-blk device
            let block_device_arc = Arc::new(virtio_device);
            match fs_driver_manager.create_from_block("ext2", block_device_arc, 1024) {
                Ok(fs) => {
                    // println!("[Test] Successfully created ext2 filesystem from virtio-blk device");

                    // Get the root node
                    let _root_node = fs.root_node();
                    // println!("[Test] Got root node with ID: {}", root_node.id());

                    // Verify filesystem type
                    assert_eq!(fs.name(), "ext2");
                    // println!("[Test] ✓ Confirmed ext2 filesystem on virtio-blk device");
                }
                Err(e) => {
                    println!("[Test] Failed to create ext2 filesystem: {:?}", e);
                    // This might happen if the image is not properly formatted
                }
            }
        }
        Err(_) => {
            panic!("Failed to read from virtio-blk device");
        }
    }

    // println!("[Test] ext2 virtio-blk integration test completed successfully");
}

#[test_case]
#[cfg(target_arch = "riscv64")]
fn test_ext2_virtio_blk_file_operations() {
    use crate::drivers::block::virtio_blk::VirtioBlockDevice;

    // println!("[Test] Testing ext2 file operations with virtio-blk...");

    // Create a virtio-blk device for testing
    let base_addr = map_ext2_blk();
    let virtio_device = VirtioBlockDevice::new(base_addr);

    // println!("[Test] Created virtio-blk device: {}", virtio_device.get_disk_name());
    // println!("[Test] Device size: {} bytes", virtio_device.get_disk_size());

    // Create ext2 filesystem from the virtio-blk device
    let fs_driver_manager = get_fs_driver_manager();
    let block_device_arc = Arc::new(virtio_device);

    match fs_driver_manager.create_from_block("ext2", block_device_arc, 1024) {
        Ok(fs) => {
            // println!("[Test] Successfully created ext2 filesystem from virtio-blk device");

            // Get the root node
            let root_node = fs.root_node();
            // println!("[Test] Got root node for file operations");

            // Test 1: Read root directory
            // println!("[Test] Reading root directory...");
            match fs.readdir(&root_node) {
                Ok(entries) => {
                    // println!("[Test] Root directory contains {} entries", entries.len());
                    for _entry in &entries {
                        // println!("[Test] Found: {} (type: {:?})", entry.name, entry.file_type);
                    }
                    // println!("[Test] ✓ Root directory read successful");
                }
                Err(e) => {
                    panic!("Could not read root directory: {:?}", e);
                }
            }

            // Test 2: Look for and read hello.txt file
            // println!("[Test] Looking for hello.txt file...");
            match fs.lookup(&root_node, &String::from("hello.txt")) {
                Ok(file_node) => {
                    // println!("[Test] Successfully found hello.txt");
                    match fs.open(&file_node, 0) {
                        Ok(file_obj) => {
                            let mut buffer = vec![0u8; 64];
                            match file_obj.read(&mut buffer) {
                                Ok(bytes_read) => {
                                    // println!("[Test] Read {} bytes from hello.txt", bytes_read);

                                    // Convert to string and verify content
                                    let content = core::str::from_utf8(&buffer[..bytes_read])
                                        .unwrap_or("INVALID_UTF8");
                                    // println!("[Test] File content: '{}'", content);

                                    let expected = "Hello, Scarlet!\n";
                                    assert_eq!(
                                        content, expected,
                                        "hello.txt content should match expected text"
                                    );
                                    // println!("[Test] ✓ File read operation successful");
                                }
                                Err(e) => {
                                    panic!("Failed to read from hello.txt: {:?}", e);
                                }
                            }
                        }
                        Err(e) => {
                            panic!("Failed to open hello.txt: {:?}", e);
                        }
                    }
                }
                Err(_e) => {
                    // println!("[Test] Could not find hello.txt: {:?}", e);
                }
            }

            // Test 3: Look for and read readme.txt file
            println!("[Test] Looking for readme.txt file...");
            match fs.lookup(&root_node, &String::from("readme.txt")) {
                Ok(file_node) => {
                    println!("[Test] Successfully found readme.txt");
                    match fs.open(&file_node, 0) {
                        Ok(file_obj) => {
                            let mut buffer = vec![0u8; 128]; // Enough for longer content
                            match file_obj.read(&mut buffer) {
                                Ok(bytes_read) => {
                                    println!("[Test] Read {} bytes from readme.txt", bytes_read);

                                    // Convert to string and verify content
                                    let content = core::str::from_utf8(&buffer[..bytes_read])
                                        .unwrap_or("INVALID_UTF8");
                                    println!("[Test] File content: '{}'", content);

                                    let expected =
                                        "This is a test file for ext2 filesystem implementation.\n";
                                    assert_eq!(
                                        content, expected,
                                        "readme.txt content should match expected text"
                                    );
                                    println!("[Test] ✓ Second file read operation successful");
                                }
                                Err(e) => {
                                    panic!("Failed to read from readme.txt: {:?}", e);
                                }
                            }
                        }
                        Err(e) => {
                            panic!("Failed to open readme.txt: {:?}", e);
                        }
                    }
                }
                Err(e) => {
                    panic!("Failed to lookup readme.txt: {:?}", e);
                }
            }

            // Test 4: Test directory operations
            println!("[Test] Testing directory operations...");
            match fs.lookup(&root_node, &String::from("test_files")) {
                Ok(dir_node) => {
                    println!("[Test] Successfully looked up test_files directory");
                    match fs.readdir(&dir_node) {
                        Ok(entries) => {
                            println!(
                                "[Test] test_files directory contains {} entries",
                                entries.len()
                            );
                            for entry in &entries {
                                println!(
                                    "[Test] Found in test_files: {} (type: {:?})",
                                    entry.name, entry.file_type
                                );
                            }
                            println!("[Test] ✓ Directory read operation successful");
                        }
                        Err(e) => {
                            panic!("Could not read test_files directory: {:?}", e);
                        }
                    }
                }
                Err(e) => {
                    panic!("Could not lookup test_files directory: {:?}", e);
                }
            }

            println!("[Test] All ext2 file operations completed successfully!");
        }
        Err(e) => {
            panic!(
                "Failed to create ext2 filesystem from virtio-blk device: {:?}",
                e
            );
        }
    }

    println!("[Test] ext2 virtio-blk file operations test completed successfully");
}

#[test_case]
#[cfg(target_arch = "riscv64")]
fn test_ext2_virtio_blk_write_operations() {
    use crate::drivers::block::virtio_blk::VirtioBlockDevice;

    println!("[Test] Starting ext2 virtio-blk write operations test...");

    // Create a virtio-blk device for testing
    let base_addr = map_ext2_blk();
    let virtio_dev = VirtioBlockDevice::new(base_addr);

    // Register the ext2 driver if not already registered
    let fs_driver_manager = get_fs_driver_manager();
    fs_driver_manager.register_driver(Box::new(super::Ext2Driver));

    // Create an ext2 filesystem instance using the virtio-blk device
    match fs_driver_manager.create_from_block("ext2", Arc::new(virtio_dev), 1024) {
        Ok(fs) => {
            println!("[Test] Successfully created ext2 filesystem from virtio-blk device");

            // Get the root node
            let root_node = fs.root_node();
            println!("[Test] Got root node for write operations");

            // Test 1: Try to create a new file in the root directory
            println!("[Test] Testing file creation...");
            let new_filename = String::from("test_write.txt");
            match fs.create(&root_node, &new_filename, FileType::RegularFile, 0o644) {
                Ok(new_file_node) => {
                    println!("[Test] Successfully created new file: {}", new_filename);

                    // Test 2: Write data to the new file
                    match fs.open(&new_file_node, 0x01) {
                        // 0x01 = write flag
                        Ok(file_obj) => {
                            let test_data = b"Hello, this is a test write to ext2 filesystem!";
                            match file_obj.write(test_data) {
                                Ok(bytes_written) => {
                                    println!(
                                        "[Test] Successfully wrote {} bytes to {}",
                                        bytes_written, new_filename
                                    );
                                    assert_eq!(
                                        bytes_written,
                                        test_data.len(),
                                        "All bytes should be written"
                                    );

                                    // Test 3: Read back the data we just wrote
                                    match file_obj
                                        .seek(crate::object::capability::file::SeekFrom::Start(0))
                                    {
                                        Ok(_) => {
                                            let mut read_buffer = vec![0u8; test_data.len()];
                                            match file_obj.read(&mut read_buffer) {
                                                Ok(bytes_read) => {
                                                    println!(
                                                        "[Test] Read back {} bytes from written file",
                                                        bytes_read
                                                    );
                                                    let read_content = core::str::from_utf8(
                                                        &read_buffer[..bytes_read],
                                                    )
                                                    .unwrap_or("INVALID_UTF8");
                                                    let original_content =
                                                        core::str::from_utf8(test_data)
                                                            .unwrap_or("INVALID_UTF8");

                                                    assert_eq!(
                                                        read_content, original_content,
                                                        "Read content should match written content"
                                                    );
                                                    println!(
                                                        "[Test] ✓ Write-read verification successful"
                                                    );
                                                }
                                                Err(e) => {
                                                    panic!(
                                                        "Could not read back written data: {:?}",
                                                        e
                                                    );
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            panic!("Could not seek to beginning of file: {:?}", e);
                                        }
                                    }
                                }
                                Err(e) => {
                                    panic!("Could not write to file: {:?}", e);
                                }
                            }
                        }
                        Err(e) => {
                            panic!("Could not open file for writing: {:?}", e);
                        }
                    }
                }
                Err(e) => {
                    panic!("Could not create new file: {:?}", e);
                    // This is expected since ext2 write operations require proper implementation
                }
            }

            // Test 4: Try to create a directory
            println!("[Test] Testing directory creation...");
            let new_dirname = String::from("test_new_dir");
            match fs.create(&root_node, &new_dirname, FileType::Directory, 0o755) {
                Ok(new_dir_node) => {
                    println!("[Test] Successfully created directory: {}", new_dirname);

                    // Test directory listing
                    match fs.readdir(&new_dir_node) {
                        Ok(entries) => {
                            println!("[Test] New directory contains {} entries", entries.len());
                            for entry in &entries {
                                println!(
                                    "[Test] Found in new dir: {} (type: {:?})",
                                    entry.name, entry.file_type
                                );
                            }
                        }
                        Err(e) => {
                            panic!("[Test] Could not read new directory: {:?}", e);
                        }
                    }
                }
                Err(e) => {
                    panic!("[Test] Could not create directory: {:?}", e);
                }
            }

            // Test 5: Complex nested operations
            println!("[Test] Testing complex nested operations...");
            let top_dir = "complex_test";
            let sub_dir = "nested_subdir";
            let file_in_nested_dir = "nested_file.txt";

            // First create top-level directory
            match fs.create(
                &root_node,
                &String::from(top_dir),
                FileType::Directory,
                0o755,
            ) {
                Ok(top_dir_node) => {
                    println!("[Test] ✓ Created top-level directory: {}", top_dir);

                    // Create subdirectory inside the top-level directory
                    match fs.create(
                        &top_dir_node,
                        &String::from(sub_dir),
                        FileType::Directory,
                        0o755,
                    ) {
                        Ok(sub_dir_node) => {
                            println!("[Test] ✓ Created subdirectory: {}/{}", top_dir, sub_dir);

                            // Create a file in the subdirectory
                            match fs.create(
                                &sub_dir_node,
                                &String::from(file_in_nested_dir),
                                FileType::RegularFile,
                                0o644,
                            ) {
                                Ok(nested_file_node) => {
                                    println!(
                                        "[Test] ✓ Created file in nested directory: {}/{}/{}",
                                        top_dir, sub_dir, file_in_nested_dir
                                    );

                                    // Write data to the file in nested directory
                                    match fs.open(&nested_file_node, 0) {
                                        Ok(nested_file_obj) => {
                                            let nested_content = b"File in nested directory!";
                                            match nested_file_obj.write(nested_content) {
                                                Ok(_bytes_written) => {
                                                    println!(
                                                        "[Test] ✓ Written data to file in nested directory"
                                                    );
                                                }
                                                Err(e) => {
                                                    panic!(
                                                        "Failed to write to file in nested directory: {:?}",
                                                        e
                                                    );
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            panic!(
                                                "Failed to open file in nested directory for writing: {:?}",
                                                e
                                            );
                                        }
                                    }
                                }
                                Err(e) => {
                                    panic!("Failed to create file in nested directory: {:?}", e);
                                }
                            }
                        }
                        Err(e) => {
                            panic!("Failed to create subdirectory: {:?}", e);
                        }
                    }
                }
                Err(e) => {
                    panic!("Failed to create top-level directory: {:?}", e);
                }
            }

            println!("[Test] ✓ Complex write operations completed");

            // Test 6: Verify operations by reading back nested directory and file
            println!("[Test] Verifying nested directory and file...");
            match fs.lookup(&root_node, &String::from(top_dir)) {
                Ok(top_dir_node) => match fs.readdir(&top_dir_node) {
                    Ok(entries) => {
                        println!(
                            "[Test] Top-level directory contains {} entries",
                            entries.len()
                        );
                        for entry in &entries {
                            println!(
                                "[Test] Found in top dir: {} (type: {:?})",
                                entry.name, entry.file_type
                            );
                        }
                        println!("[Test] ✓ Top-level directory listing successful");
                    }
                    Err(e) => {
                        panic!("Failed to read top-level directory: {:?}", e);
                    }
                },
                Err(e) => {
                    panic!("Failed to lookup top-level directory: {:?}", e);
                }
            }

            println!(
                "[Test] All ext2 write tests completed (some operations expected to fail due to incomplete write support)"
            );
        }
        Err(e) => {
            panic!(
                "Failed to create ext2 filesystem from virtio-blk device: {:?}",
                e
            );
        }
    }

    println!("[Test] ext2 virtio-blk write operations test completed");
}

/// Test ext2 delete operations with virtio-blk
#[test_case]
#[cfg(target_arch = "riscv64")]
fn test_ext2_virtio_blk_delete_operations() {
    use crate::drivers::block::virtio_blk::VirtioBlockDevice;

    println!("[Test] Starting ext2 delete operations test...");

    // Create a virtio-blk device for testing
    let base_addr = map_ext2_blk();
    let virtio_dev = VirtioBlockDevice::new(base_addr);

    // Register the ext2 driver if not already registered
    let fs_driver_manager = get_fs_driver_manager();
    fs_driver_manager.register_driver(Box::new(super::Ext2Driver));

    // Create an ext2 filesystem instance using the virtio-blk device
    match fs_driver_manager.create_from_block("ext2", Arc::new(virtio_dev), 1024) {
        Ok(fs) => {
            println!("[Test] Successfully created ext2 filesystem from virtio-blk device");

            let root_node = fs.root_node();

            // Test 1: Try to delete . and .. entries (should fail)
            println!("[Test] Testing deletion of special entries...");

            let dot_name = String::from(".");
            match fs.remove(&root_node, &dot_name) {
                Ok(_) => {
                    panic!("Deletion of '.' should not be allowed");
                }
                Err(_) => {
                    println!("[Test] ✓ Correctly prevented deletion of '.' entry");
                }
            }

            let dotdot_name = String::from("..");
            match fs.remove(&root_node, &dotdot_name) {
                Ok(_) => {
                    panic!("Deletion of '..' should not be allowed");
                }
                Err(_) => {
                    println!("[Test] ✓ Correctly prevented deletion of '..' entry");
                }
            }

            // Test 2: Create and delete files with various names
            println!("[Test] Testing deletion of files with various names...");

            let test_names = vec![
                "short.txt",
                "very_long_filename_that_tests_name_length_limits.txt",
                "with spaces.txt",
                "with-dashes.txt",
                "with_underscores.txt",
                "with.dots.txt",
                "123numbers.txt",
            ];

            for name in &test_names {
                let file_name = String::from(*name);

                // Create file
                match fs.create(&root_node, &file_name, FileType::RegularFile, 0o644) {
                    Ok(_) => {
                        println!("[Test] ✓ Created file: {}", file_name);

                        // Try to delete it
                        match fs.remove(&root_node, &file_name) {
                            Ok(_) => {
                                println!("[Test] ✓ Successfully deleted file: {}", file_name);

                                // Verify the file is really gone
                                match fs.lookup(&root_node, &file_name) {
                                    Ok(_) => {
                                        panic!("[Test] Deleted file '{}' still exists!", file_name);
                                    }
                                    Err(_) => {
                                        println!(
                                            "[Test] ✓ Confirmed file '{}' is deleted",
                                            file_name
                                        );
                                    }
                                }
                            }
                            Err(e) => {
                                panic!("[Test] Failed to delete file '{}': {:?}", file_name, e);
                            }
                        }
                    }
                    Err(e) => {
                        panic!("[Test] Failed to create file '{}': {:?}", file_name, e);
                    }
                }
            }

            // Test 3: Create and delete nested directories
            println!("[Test] Testing nested directory deletion...");

            let parent_dir = String::from("parent_dir");
            match fs.create(&root_node, &parent_dir, FileType::Directory, 0o755) {
                Ok(parent_node) => {
                    println!("[Test] ✓ Created parent directory: {}", parent_dir);

                    let child_dir = String::from("child_dir");
                    match fs.create(&parent_node, &child_dir, FileType::Directory, 0o755) {
                        Ok(child_node) => {
                            println!("[Test] ✓ Created child directory: {}", child_dir);

                            // Create a file in the child directory
                            let nested_file = String::from("nested_file.txt");
                            match fs.create(&child_node, &nested_file, FileType::RegularFile, 0o644)
                            {
                                Ok(_) => {
                                    println!("[Test] ✓ Created nested file: {}", nested_file);

                                    // Delete the nested file first
                                    match fs.remove(&child_node, &nested_file) {
                                        Ok(_) => {
                                            println!("[Test] ✓ Successfully deleted nested file");

                                            // Verify the file is really gone
                                            match fs.lookup(&child_node, &nested_file) {
                                                Ok(_) => {
                                                    panic!("[Test] Deleted file still exists!");
                                                }
                                                Err(_) => {
                                                    println!(
                                                        "[Test] ✓ Confirmed nested file is deleted"
                                                    );
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            panic!("[Test] Failed to delete nested file: {:?}", e);
                                        }
                                    }

                                    // Nonempty parents cannot be removed. Detached
                                    // directory nodes retain their inode until the last
                                    // reference is released, even after unlink succeeds.
                                    let child_id = child_node.id();
                                    let parent_id = parent_node.id();
                                    assert_eq!(
                                        fs.remove(&root_node, &parent_dir).unwrap_err().kind,
                                        FileSystemErrorKind::DirectoryNotEmpty
                                    );
                                    fs.remove(&parent_node, &child_dir).unwrap();
                                    assert_eq!(
                                        fs.lookup(&parent_node, &child_dir).unwrap_err().kind,
                                        FileSystemErrorKind::NotFound
                                    );
                                    assert_eq!(child_node.id(), child_id);
                                    assert_eq!(
                                        child_node.metadata().unwrap().file_type,
                                        FileType::Directory
                                    );
                                    fs.remove(&root_node, &parent_dir).unwrap();
                                    assert_eq!(
                                        fs.lookup(&root_node, &parent_dir).unwrap_err().kind,
                                        FileSystemErrorKind::NotFound
                                    );
                                    assert_eq!(parent_node.id(), parent_id);
                                    assert_eq!(
                                        parent_node.metadata().unwrap().file_type,
                                        FileType::Directory
                                    );
                                }
                                Err(e) => {
                                    panic!("[Test] Failed to create nested file: {:?}", e);
                                }
                            }
                        }
                        Err(e) => {
                            panic!("[Test] Failed to create child directory: {:?}", e);
                        }
                    }
                }
                Err(e) => {
                    panic!("[Test] Failed to create parent directory: {:?}", e);
                }
            }

            // Test 4: Test deletion of non-existent files (should fail gracefully)
            println!("[Test] Testing deletion of non-existent files...");

            let nonexistent_file = String::from("this_file_does_not_exist.txt");
            match fs.remove(&root_node, &nonexistent_file) {
                Ok(_) => {
                    panic!("[Test] Deletion of non-existent file should fail");
                }
                Err(_) => {
                    println!("[Test] ✓ Correctly failed to delete non-existent file");
                }
            }

            let nonexistent_dir = String::from("this_dir_does_not_exist");
            match fs.remove(&root_node, &nonexistent_dir) {
                Ok(_) => {
                    panic!("[Test] Deletion of non-existent directory should fail");
                }
                Err(_) => {
                    println!("[Test] ✓ Correctly failed to delete non-existent directory");
                }
            }

            // Test 5: Test deletion with special characters in names
            println!("[Test] Testing deletion of files with special characters...");

            let special_names = vec![
                "file with spaces.txt",
                "file-with-hyphens.txt",
                "file_with_underscores.txt",
                "file.with.many.dots.txt",
                "123numeric_start.txt",
                "UPPERCASE.TXT",
                "mixedCaSe.txt",
            ];

            for name in &special_names {
                let file_name = String::from(*name);

                // Create file with special name
                match fs.create(&root_node, &file_name, FileType::RegularFile, 0o644) {
                    Ok(_) => {
                        println!("[Test] ✓ Created file with special name: {}", file_name);

                        // Delete it
                        match fs.remove(&root_node, &file_name) {
                            Ok(_) => {
                                println!(
                                    "[Test] ✓ Successfully deleted file with special name: {}",
                                    file_name
                                );
                            }
                            Err(e) => {
                                panic!(
                                    "[Test] Failed to delete file with special name '{}': {:?}",
                                    file_name, e
                                );
                            }
                        }
                    }
                    Err(e) => {
                        panic!(
                            "[Test] Failed to create file with special name '{}': {:?}",
                            file_name, e
                        );
                    }
                }
            }

            // Test 6: Test bulk creation and deletion
            println!("[Test] Testing bulk creation and deletion...");

            let mut created_files = Vec::new();
            for i in 0..10 {
                let file_name = format!("bulk_test_file_{}.txt", i);
                match fs.create(&root_node, &file_name, FileType::RegularFile, 0o644) {
                    Ok(_) => {
                        println!("[Test] ✓ Created bulk file: {}", file_name);
                        created_files.push(file_name);
                    }
                    Err(e) => {
                        panic!("[Test] Failed to create bulk file {}: {:?}", file_name, e);
                    }
                }
            }

            // Delete all bulk files
            for file_name in &created_files {
                match fs.remove(&root_node, file_name) {
                    Ok(_) => {
                        println!("[Test] ✓ Successfully deleted bulk file: {}", file_name);
                    }
                    Err(e) => {
                        panic!("[Test] Failed to delete bulk file '{}': {:?}", file_name, e);
                    }
                }
            }

            // Test 7: Verify directory state after all deletions
            println!("[Test] Verifying root directory state after all deletions...");
            match fs.readdir(&root_node) {
                Ok(entries) => {
                    println!(
                        "[Test] Root directory contains {} entries after all deletion tests",
                        entries.len()
                    );
                    for entry in &entries {
                        println!(
                            "[Test] Remaining entry: {} (type: {:?})",
                            entry.name, entry.file_type
                        );
                    }

                    // Should only have the original files and directories, plus "." and ".."
                    let expected_system_entries = vec![".", ".."];
                    let mut system_entry_count = 0;

                    for entry in &entries {
                        if expected_system_entries.contains(&entry.name.as_str()) {
                            system_entry_count += 1;
                        }
                    }

                    if system_entry_count == expected_system_entries.len() {
                        println!("[Test] ✓ System entries (. and ..) are present");
                    } else {
                        panic!(
                            "[Test] System entries count mismatch. Expected {}, found {}",
                            expected_system_entries.len(),
                            system_entry_count
                        );
                    }

                    println!("[Test] ✓ Root directory integrity maintained after all deletions");
                }
                Err(e) => {
                    panic!(
                        "[Test] Failed to read root directory after all deletions: {:?}",
                        e
                    );
                }
            }

            println!("[Test] ext2 delete edge cases test completed");
        }
        Err(e) => {
            panic!(
                "Failed to create ext2 filesystem from virtio-blk device: {:?}",
                e
            );
        }
    }
}

#[test_case]
#[cfg(target_arch = "riscv64")]
fn test_ext2_virtio_blk_symlink_operations() {
    use crate::drivers::block::virtio_blk::VirtioBlockDevice;

    let fs_driver_manager = get_fs_driver_manager();

    // Get VirtIO block device for ext2-test.img
    let base_addr = map_ext2_blk();
    let virtio_device = VirtioBlockDevice::new(base_addr);
    let block_device_arc = Arc::new(virtio_device);

    match fs_driver_manager.create_from_block("ext2", block_device_arc, 512) {
        Ok(fs) => {
            // println!("[Test] Starting ext2 symlink operations test");

            let root_node = fs.root_node();

            // Test 1: Create a fast symlink (short target path)
            let fast_target = "/short/path".to_string();
            let fast_symlink = match fs.create(
                &root_node,
                &"fast_link".to_string(),
                FileType::SymbolicLink(fast_target.clone()),
                0o777,
            ) {
                Ok(node) => node,
                Err(e) => {
                    panic!("[Test] Failed to create fast symlink: {:?}", e);
                }
            };

            // Test 2: Read fast symlink target
            match fast_symlink.read_link() {
                Ok(target) => {
                    if target == fast_target {
                        // println!("[Test] ✓ Fast symlink target read correctly: {}", target);
                    } else {
                        panic!(
                            "[Test] Fast symlink target mismatch. Expected: {}, Got: {}",
                            fast_target, target
                        );
                    }
                }
                Err(e) => {
                    panic!("[Test] Failed to read fast symlink target: {:?}", e);
                }
            }

            // Test 3: Create a slow symlink (long target path)
            // println!("[Test] Creating slow symlink...");
            let slow_target = "/this/is/a/very/long/path/that/exceeds/sixty/characters/and/should/be/stored/in/data/blocks".to_string();
            let slow_symlink = match fs.create(
                &root_node,
                &"slow_link".to_string(),
                FileType::SymbolicLink(slow_target.clone()),
                0o777,
            ) {
                Ok(node) => {
                    // println!("[Test] ✓ Slow symlink created successfully");
                    node
                }
                Err(e) => {
                    panic!("[Test] Failed to create slow symlink: {:?}", e);
                }
            };

            // Test 4: Read slow symlink target
            match slow_symlink.read_link() {
                Ok(target) => {
                    if target == slow_target {
                        // println!("[Test] ✓ Slow symlink target read correctly (length: {})", target.len());
                    } else {
                        panic!(
                            "[Test] Slow symlink target mismatch. Expected length: {}, Got length: {}",
                            slow_target.len(),
                            target.len()
                        );
                    }
                }
                Err(e) => {
                    panic!("[Test] Failed to read slow symlink target: {:?}", e);
                }
            }

            // Test 5: Verify symlinks appear in directory listing
            // println!("[Test] Checking directory listing for symlinks...");
            match fs.readdir(&root_node) {
                Ok(entries) => {
                    let mut fast_link_found = false;
                    let mut slow_link_found = false;

                    for entry in &entries {
                        if entry.name == "fast_link" {
                            fast_link_found = true;
                            // println!("[Test] ✓ Fast symlink found in directory listing");
                        }
                        if entry.name == "slow_link" {
                            slow_link_found = true;
                            // println!("[Test] ✓ Slow symlink found in directory listing");
                        }
                    }

                    if !fast_link_found {
                        panic!("[Test] Fast symlink not found in directory listing");
                    }
                    if !slow_link_found {
                        panic!("[Test] Slow symlink not found in directory listing");
                    }
                }
                Err(e) => {
                    panic!("[Test] Failed to read directory entries: {:?}", e);
                }
            }

            // Test 6: Verify file type detection
            println!("[Test] Verifying symlink file types...");
            match fast_symlink.file_type() {
                Ok(FileType::SymbolicLink(_)) => {
                    println!("[Test] ✓ Fast symlink file type detected correctly");
                }
                Ok(other) => {
                    panic!(
                        "[Test] Fast symlink file type incorrect. Expected SymbolicLink, got: {:?}",
                        other
                    );
                }
                Err(e) => {
                    panic!("[Test] Failed to get fast symlink file type: {:?}", e);
                }
            }

            match slow_symlink.file_type() {
                Ok(FileType::SymbolicLink(_)) => {
                    println!("[Test] ✓ Slow symlink file type detected correctly");
                }
                Ok(other) => {
                    panic!(
                        "[Test] Slow symlink file type incorrect. Expected SymbolicLink, got: {:?}",
                        other
                    );
                }
                Err(e) => {
                    panic!("[Test] Failed to get slow symlink file type: {:?}", e);
                }
            }

            // Test 7: Test symlink deletion
            println!("[Test] Testing symlink deletion...");
            match fs.remove(&root_node, &"fast_link".to_string()) {
                Ok(_) => {
                    println!("[Test] ✓ Fast symlink deleted successfully");
                }
                Err(e) => {
                    panic!("[Test] Failed to delete fast symlink: {:?}", e);
                }
            }

            match fs.remove(&root_node, &"slow_link".to_string()) {
                Ok(_) => {
                    println!("[Test] ✓ Slow symlink deleted successfully");
                }
                Err(e) => {
                    panic!("[Test] Failed to delete slow symlink: {:?}", e);
                }
            }

            // Test 8: Verify symlinks are removed from directory listing
            println!("[Test] Verifying symlinks are removed from directory...");
            match fs.readdir(&root_node) {
                Ok(entries) => {
                    let mut fast_link_found = false;
                    let mut slow_link_found = false;

                    for entry in &entries {
                        if entry.name == "fast_link" {
                            fast_link_found = true;
                        }
                        if entry.name == "slow_link" {
                            slow_link_found = true;
                        }
                    }

                    if fast_link_found {
                        panic!("[Test] Fast symlink still found in directory after deletion");
                    }
                    if slow_link_found {
                        panic!("[Test] Slow symlink still found in directory after deletion");
                    }

                    println!("[Test] ✓ Both symlinks properly removed from directory");
                }
                Err(e) => {
                    panic!(
                        "[Test] Failed to read directory entries after deletion: {:?}",
                        e
                    );
                }
            }

            println!("[Test] ✓ ext2 symlink operations test completed successfully");
        }
        Err(e) => {
            panic!(
                "Failed to create ext2 filesystem from virtio-blk device: {:?}",
                e
            );
        }
    }
}

#[test_case]
#[cfg(target_arch = "riscv64")]
fn test_ext2_virtio_blk_symlink_edge_cases() {
    use crate::drivers::block::virtio_blk::VirtioBlockDevice;

    let fs_driver_manager = get_fs_driver_manager();

    // Get VirtIO block device for ext2-test.img
    let base_addr = map_ext2_blk();
    let virtio_device = VirtioBlockDevice::new(base_addr);
    let block_device_arc = Arc::new(virtio_device);

    match fs_driver_manager.create_from_block("ext2", block_device_arc, 512) {
        Ok(fs) => {
            println!("[Test] Starting ext2 symlink edge cases test");

            let root_node = fs.root_node();

            // Test 1: Create symlink with exactly 60 character target (boundary case)
            println!("[Test] Testing 60-character target (fast/slow boundary)...");
            let boundary_target =
                "123456789012345678901234567890123456789012345678901234567890".to_string(); // Exactly 60 chars
            assert_eq!(boundary_target.len(), 60);

            let boundary_symlink = match fs.create(
                &root_node,
                &"boundary_link".to_string(),
                FileType::SymbolicLink(boundary_target.clone()),
                0o777,
            ) {
                Ok(node) => {
                    println!("[Test] ✓ Boundary symlink (60 chars) created successfully");
                    node
                }
                Err(e) => {
                    panic!("[Test] Failed to create boundary symlink: {:?}", e);
                }
            };

            // Verify boundary symlink target
            match boundary_symlink.read_link() {
                Ok(target) => {
                    if target == boundary_target {
                        println!("[Test] ✓ Boundary symlink target read correctly");
                    } else {
                        panic!("[Test] Boundary symlink target mismatch");
                    }
                }
                Err(e) => {
                    panic!("[Test] Failed to read boundary symlink target: {:?}", e);
                }
            }

            // Test 2: Create symlink with 61 character target (should be slow symlink)
            println!("[Test] Testing 61-character target (slow symlink)...");
            let slow_61_target =
                "1234567890123456789012345678901234567890123456789012345678901".to_string(); // 61 chars
            assert_eq!(slow_61_target.len(), 61);

            let slow_61_symlink = match fs.create(
                &root_node,
                &"slow_61_link".to_string(),
                FileType::SymbolicLink(slow_61_target.clone()),
                0o777,
            ) {
                Ok(node) => {
                    println!("[Test] ✓ 61-char slow symlink created successfully");
                    node
                }
                Err(e) => {
                    panic!("[Test] Failed to create 61-char slow symlink: {:?}", e);
                }
            };

            // Verify 61-char symlink target
            match slow_61_symlink.read_link() {
                Ok(target) => {
                    if target == slow_61_target {
                        println!("[Test] ✓ 61-char slow symlink target read correctly");
                    } else {
                        panic!("[Test] 61-char slow symlink target mismatch");
                    }
                }
                Err(e) => {
                    panic!("[Test] Failed to read 61-char slow symlink target: {:?}", e);
                }
            }

            // Test 3: Create symlink with empty target
            println!("[Test] Testing empty target symlink...");
            let empty_target = "".to_string();

            let empty_symlink = match fs.create(
                &root_node,
                &"empty_link".to_string(),
                FileType::SymbolicLink(empty_target.clone()),
                0o777,
            ) {
                Ok(node) => {
                    println!("[Test] ✓ Empty target symlink created successfully");
                    node
                }
                Err(e) => {
                    panic!("[Test] Failed to create empty target symlink: {:?}", e);
                }
            };

            // Verify empty symlink target
            match empty_symlink.read_link() {
                Ok(target) => {
                    if target == empty_target {
                        println!("[Test] ✓ Empty target symlink read correctly");
                    } else {
                        panic!("[Test] Empty target symlink mismatch");
                    }
                }
                Err(e) => {
                    panic!("[Test] Failed to read empty target symlink: {:?}", e);
                }
            }

            // Test 4: Test calling read_link on non-symlink (should fail)
            println!("[Test] Testing read_link on non-symlink...");
            let regular_file = match fs.create(
                &root_node,
                &"regular_file".to_string(),
                FileType::RegularFile,
                0o644,
            ) {
                Ok(node) => node,
                Err(e) => {
                    panic!("[Test] Failed to create regular file: {:?}", e);
                }
            };

            match regular_file.read_link() {
                Ok(_) => {
                    panic!("[Test] read_link on regular file should have failed");
                }
                Err(e) => {
                    if e.kind == FileSystemErrorKind::NotSupported {
                        println!("[Test] ✓ read_link correctly failed on non-symlink");
                    } else {
                        panic!("[Test] read_link failed with wrong error type: {:?}", e);
                    }
                }
            }

            // Cleanup: Remove test files
            fs.remove(&root_node, &"boundary_link".to_string()).ok();
            fs.remove(&root_node, &"slow_61_link".to_string()).ok();
            fs.remove(&root_node, &"empty_link".to_string()).ok();
            fs.remove(&root_node, &"regular_file".to_string()).ok();

            println!("[Test] ✓ ext2 symlink edge cases test completed successfully");
        }
        Err(e) => {
            panic!(
                "Failed to create ext2 filesystem from virtio-blk device: {:?}",
                e
            );
        }
    }
}

// Test device file creation with ext2
#[test_case]
#[cfg(target_arch = "riscv64")]
fn test_ext2_device_file_creation() {
    use crate::drivers::block::virtio_blk::VirtioBlockDevice;
    use crate::{
        device::DeviceType,
        fs::{DeviceFileInfo, FileType},
    };

    let fs_driver_manager = get_fs_driver_manager();

    // Get VirtIO block device for ext2-test.img
    let base_addr = map_ext2_blk();
    let virtio_device = VirtioBlockDevice::new(base_addr);
    let block_device_arc = Arc::new(virtio_device);

    match fs_driver_manager.create_from_block("ext2", block_device_arc, 512) {
        Ok(fs) => {
            let root_node = fs.root_node();

            // Test 1: Create a character device file (e.g., /dev/tty0)
            let char_device_info = DeviceFileInfo {
                device_id: 0x0400, // major=4, minor=0 (typical for tty0)
                device_type: DeviceType::Char,
            };

            let char_device_node = match fs.create(
                &root_node,
                &"tty0".to_string(),
                FileType::CharDevice(char_device_info),
                0o666,
            ) {
                Ok(node) => node,
                Err(e) => {
                    panic!("[Test] Failed to create character device: {:?}", e);
                }
            };

            // Verify character device type
            match char_device_node.file_type() {
                Ok(FileType::CharDevice(info)) => {
                    assert_eq!(info.device_id, 0x0400);
                    assert_eq!(info.device_type, DeviceType::Char);
                    // Test passed successfully
                }
                Ok(other) => {
                    panic!("[Test] Character device has wrong type: {:?}", other);
                }
                Err(e) => {
                    panic!("[Test] Failed to get character device type: {:?}", e);
                }
            }

            // Test 2: Create a block device file (e.g., /dev/sda1)
            let block_device_info = DeviceFileInfo {
                device_id: 0x0801, // major=8, minor=1 (typical for sda1)
                device_type: DeviceType::Block,
            };

            let block_device_node = match fs.create(
                &root_node,
                &"sda1".to_string(),
                FileType::BlockDevice(block_device_info),
                0o666,
            ) {
                Ok(node) => node,
                Err(e) => {
                    panic!("[Test] Failed to create block device: {:?}", e);
                }
            };

            // Verify block device type
            match block_device_node.file_type() {
                Ok(FileType::BlockDevice(info)) => {
                    assert_eq!(info.device_id, 0x0801);
                    assert_eq!(info.device_type, DeviceType::Block);
                    // Test passed successfully
                }
                Ok(other) => {
                    panic!("[Test] Block device has wrong type: {:?}", other);
                }
                Err(e) => {
                    panic!("[Test] Failed to get block device type: {:?}", e);
                }
            }

            // Test 3: Create a FIFO (pipe)
            let pipe_node =
                match fs.create(&root_node, &"my_pipe".to_string(), FileType::Pipe, 0o666) {
                    Ok(node) => node,
                    Err(e) => {
                        panic!("[Test] Failed to create pipe: {:?}", e);
                    }
                };

            // Verify pipe type
            match pipe_node.file_type() {
                Ok(FileType::Pipe) => {
                    // Test passed successfully
                }
                Ok(other) => {
                    panic!("[Test] Pipe has wrong type: {:?}", other);
                }
                Err(e) => {
                    panic!("[Test] Failed to get pipe type: {:?}", e);
                }
            }

            // Test 4: Create a socket
            let socket_node = match fs.create(
                &root_node,
                &"my_socket".to_string(),
                FileType::Socket(SocketFileInfo {
                    socket_id: crate::fs::UNBOUND_SOCKET_ID,
                }),
                0o666,
            ) {
                Ok(node) => node,
                Err(e) => {
                    panic!("[Test] Failed to create socket: {:?}", e);
                }
            };

            // Verify socket type
            match socket_node.file_type() {
                Ok(FileType::Socket(_)) => {
                    // Test passed successfully
                }
                Ok(other) => {
                    panic!("[Test] Socket has wrong type: {:?}", other);
                }
                Err(e) => {
                    panic!("[Test] Failed to get socket type: {:?}", e);
                }
            }

            // Test 5: Verify all devices appear in directory listing
            match fs.readdir(&root_node) {
                Ok(entries) => {
                    let mut tty0_found = false;
                    let mut sda1_found = false;
                    let mut pipe_found = false;
                    let mut socket_found = false;

                    for entry in &entries {
                        match entry.name.as_str() {
                            "tty0" => {
                                tty0_found = true;
                                assert_eq!(entry.file_type, FileType::CharDevice(char_device_info));
                            }
                            "sda1" => {
                                sda1_found = true;
                                assert_eq!(
                                    entry.file_type,
                                    FileType::BlockDevice(block_device_info)
                                );
                            }
                            "my_pipe" => {
                                pipe_found = true;
                                assert_eq!(entry.file_type, FileType::Pipe);
                            }
                            "my_socket" => {
                                socket_found = true;
                                assert!(matches!(entry.file_type, FileType::Socket(_)));
                            }
                            _ => {}
                        }
                    }

                    assert!(
                        tty0_found,
                        "Character device not found in directory listing"
                    );
                    assert!(sda1_found, "Block device not found in directory listing");
                    assert!(pipe_found, "Pipe not found in directory listing");
                    assert!(socket_found, "Socket not found in directory listing");

                    // println!("[Test] ✓ All device files created and verified successfully");
                }
                Err(e) => {
                    panic!("[Test] Failed to read directory: {:?}", e);
                }
            }
        }
        Err(_e) => {
            panic!("Failed to create ext2 filesystem from virtio-blk device");
        }
    }
}

// ========== ext2 Rename Tests ==========

/// Test renaming a file within the same directory (virtio-blk backed)
#[test_case]
#[cfg(target_arch = "riscv64")]
fn test_ext2_rename_file_same_dir() {
    use crate::drivers::block::virtio_blk::VirtioBlockDevice;

    let fs_driver_manager = get_fs_driver_manager();
    let base_addr = map_ext2_blk();
    let virtio_device = VirtioBlockDevice::new(base_addr);
    let block_device_arc = Arc::new(virtio_device);

    match fs_driver_manager.create_from_block("ext2", block_device_arc, 512) {
        Ok(fs) => {
            let root_node = fs.root_node();

            let src_name = alloc::string::String::from("rename_src.txt");
            let dst_name = alloc::string::String::from("rename_dst.txt");

            fs.create(
                &root_node,
                &src_name,
                crate::fs::FileType::RegularFile,
                0o644,
            )
            .expect("[Test] Failed to create source file for rename");

            fs.rename(&root_node, &src_name, &root_node, &dst_name)
                .expect("[Test] rename failed");

            assert!(
                fs.lookup(&root_node, &src_name).is_err(),
                "[Test] Source file should not exist after rename"
            );
            fs.lookup(&root_node, &dst_name)
                .expect("[Test] Destination file not found after rename");

            println!("[Test] ✓ ext2 rename file same dir passed");
        }
        Err(_) => {
            println!("[Test] ext2 filesystem creation failed (mock device), skipping rename test");
        }
    }
}

/// Test moving a file to a different directory (virtio-blk backed)
#[test_case]
#[cfg(target_arch = "riscv64")]
fn test_ext2_rename_file_cross_dir() {
    use crate::drivers::block::virtio_blk::VirtioBlockDevice;

    let fs_driver_manager = get_fs_driver_manager();
    let base_addr = map_ext2_blk();
    let virtio_device = VirtioBlockDevice::new(base_addr);
    let block_device_arc = Arc::new(virtio_device);

    match fs_driver_manager.create_from_block("ext2", block_device_arc, 512) {
        Ok(fs) => {
            let root_node = fs.root_node();

            let src_dir = fs
                .create(
                    &root_node,
                    &alloc::string::String::from("rename_srcdir"),
                    crate::fs::FileType::Directory,
                    0o755,
                )
                .expect("[Test] Failed to create source directory");

            let dst_dir = fs
                .create(
                    &root_node,
                    &alloc::string::String::from("rename_dstdir"),
                    crate::fs::FileType::Directory,
                    0o755,
                )
                .expect("[Test] Failed to create destination directory");

            let file_name = alloc::string::String::from("moveme.txt");
            fs.create(
                &src_dir,
                &file_name,
                crate::fs::FileType::RegularFile,
                0o644,
            )
            .expect("[Test] Failed to create source file");

            fs.rename(&src_dir, &file_name, &dst_dir, &file_name)
                .expect("[Test] cross-dir rename failed");

            assert!(
                fs.lookup(&src_dir, &file_name).is_err(),
                "[Test] File should not exist in source dir after move"
            );
            fs.lookup(&dst_dir, &file_name)
                .expect("[Test] File not found in destination dir after move");

            println!("[Test] ✓ ext2 rename file cross dir passed");
        }
        Err(_) => {
            println!(
                "[Test] ext2 filesystem creation failed (mock device), skipping rename cross-dir test"
            );
        }
    }
}

/// Test that renaming to the same path is a no-op (virtio-blk backed)
#[test_case]
#[cfg(target_arch = "riscv64")]
fn test_ext2_rename_same_path() {
    use crate::drivers::block::virtio_blk::VirtioBlockDevice;

    let fs_driver_manager = get_fs_driver_manager();
    let base_addr = map_ext2_blk();
    let virtio_device = VirtioBlockDevice::new(base_addr);
    let block_device_arc = Arc::new(virtio_device);

    match fs_driver_manager.create_from_block("ext2", block_device_arc, 512) {
        Ok(fs) => {
            let root_node = fs.root_node();

            let name = alloc::string::String::from("rename_noop.txt");
            fs.create(&root_node, &name, crate::fs::FileType::RegularFile, 0o644)
                .expect("[Test] Failed to create file");

            fs.rename(&root_node, &name, &root_node, &name)
                .expect("[Test] same-path rename failed");

            fs.lookup(&root_node, &name)
                .expect("[Test] File should still exist after same-path rename");

            println!("[Test] ✓ ext2 rename same path passed");
        }
        Err(_) => {
            println!(
                "[Test] ext2 filesystem creation failed (mock device), skipping rename same-path test"
            );
        }
    }
}

#[test_case]
fn test_ext2_truncate_preserves_blocks_after_sparse_hole() {
    use crate::fs::vfs_v2::cache::CacheId;
    use crate::mem::page_cache::PageCacheManager;

    let device = Arc::new(create_test_ext2_device());
    let transfer = |request_type, block: usize, buffer: Vec<u8>| {
        let mut results = device.submit_requests(vec![Box::new(BlockIORequest {
            request_type,
            sector: block * 2,
            sector_count: 2,
            head: 0,
            cylinder: 0,
            buffer,
        })]);
        assert_eq!(results.len(), 1);
        let result = results.remove(0);
        assert!(result.result.is_ok());
        result.request.buffer
    };
    let mut superblock = transfer(BlockIORequestType::Read, 1, vec![0; 1024]);
    superblock[12..16].copy_from_slice(&1_u32.to_le_bytes());
    transfer(BlockIORequestType::Write, 1, superblock);
    let mut descriptors = vec![0; 1024];
    descriptors[..4].copy_from_slice(&3_u32.to_le_bytes());
    descriptors[8..12].copy_from_slice(&5_u32.to_le_bytes());
    descriptors[12..14].copy_from_slice(&1_u16.to_le_bytes());
    transfer(BlockIORequestType::Write, 2, descriptors);
    // Only block 400 is free. Bitmap indexing starts at first_data_block=1.
    let mut bitmap = vec![0xff; 1024];
    bitmap[399 / 8] &= !(1 << (399 % 8));
    transfer(BlockIORequestType::Write, 3, bitmap);
    transfer(BlockIORequestType::Write, 300, vec![b'A'; 1024]);
    transfer(BlockIORequestType::Write, 302, vec![b'C'; 1024]);

    let fs = Ext2FileSystem::new(device.clone()).unwrap();
    let mut inode = Ext2Inode::empty();
    inode.mode = (EXT2_S_IFREG | 0o644).to_le();
    inode.size = 3072_u32.to_le();
    inode.blocks = 4_u32.to_le();
    inode.block[0] = 300_u32.to_le();
    inode.block[2] = 302_u32.to_le();
    fs.inode_cache.write().insert(11, inode);
    let node = Arc::new(Ext2Node::new(11, FileType::RegularFile, 11));
    node.set_filesystem(Arc::downgrade(
        &(fs.clone() as Arc<dyn FileSystemOperations>),
    ));
    let node: Arc<dyn VfsNode> = node;
    let file = fs.open(&node, 0).unwrap();
    let marker = b"dirty third block survives truncation";
    assert_eq!(file.write_at(2148, marker).unwrap(), marker.len());
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    let pinned = PageCacheManager::global().try_pin(cache_id, 0).unwrap();
    file.truncate(2560).unwrap();
    unsafe {
        let bytes = core::slice::from_raw_parts(
            crate::vm::addr::phys_to_virt(pinned.paddr()) as *const u8,
            4096,
        );
        assert_eq!(&bytes[2148..2148 + marker.len()], marker);
        assert!(bytes[2560..].iter().all(|byte| *byte == 0));
    }
    drop(pinned);

    let mut expected = vec![b'A'; 2560];
    expected[1024..2048].fill(0);
    expected[2048..].fill(b'C');
    expected[2148..2148 + marker.len()].copy_from_slice(marker);
    // Check disk before sync: sync could otherwise repair a missing write
    // from the still-correct cached page and conceal the block-order defect.
    assert_eq!(fs.read_file_content(11, 2560).unwrap(), expected);
    let stored = fs.read_inode(11).unwrap();
    let stored_blocks = stored.block;
    let stored_sectors = stored.blocks;
    assert_eq!(stored_blocks[0], 300);
    assert_eq!(stored_blocks[1], 0);
    assert_eq!(stored_blocks[2], 302);
    assert_eq!(stored_sectors, 4);

    file.sync().unwrap();
    let cache_id = CacheId::new((fs.fs_id().get() << 32) | 11);
    PageCacheManager::global().invalidate(cache_id);
    let mut reloaded = vec![0; 2560];
    assert_eq!(file.read_at(0, &mut reloaded).unwrap(), reloaded.len());
    assert_eq!(reloaded, expected);
    drop(file);
    PageCacheManager::global().invalidate(cache_id);
}

#[path = "unlink_tests.rs"]
mod unlink_tests;

#[path = "truncate_tests.rs"]
mod truncate_tests;

#[path = "large_file_tests.rs"]
mod large_file_tests;

#[path = "xattr_tests.rs"]
mod xattr_tests;

#[test_case]
fn ext2_directory_rename_persists_dotdot_and_parent_links() {
    for replace in [false, true] {
        let (device, fs) = inode_group_fixture(1, false);
        let root = fs.root_node();
        let old = fs
            .create(&root, &"old".to_string(), FileType::Directory, 0o755)
            .unwrap();
        let new = fs
            .create(&root, &"new".to_string(), FileType::Directory, 0o755)
            .unwrap();
        let child = fs
            .create(&old, &"child".to_string(), FileType::Directory, 0o755)
            .unwrap();
        fs.create(&child, &"leaf".to_string(), FileType::RegularFile, 0o644)
            .unwrap();
        if replace {
            fs.create(&new, &"moved".to_string(), FileType::Directory, 0o755)
                .unwrap();
        }
        let opened = fs.open(&child, 0).unwrap();
        let before = fs.read_inode(child.id() as u32).unwrap();
        let block = fs.get_inode_block(&before, 0).unwrap();
        let mut expected = fs.read_block_cached(block).unwrap();
        // The fixture creates '.' followed by '..'; every other byte must survive.
        expected[12..16].copy_from_slice(&(new.id() as u32).to_le_bytes());

        fs.rename(&old, &"child".to_string(), &new, &"moved".to_string())
            .unwrap();
        assert_eq!(
            fs.lookup(&old, &"child".to_string()).unwrap_err().kind,
            FileSystemErrorKind::NotFound
        );
        assert_eq!(
            fs.lookup(&new, &"moved".to_string()).unwrap().id(),
            child.id()
        );
        assert_eq!(opened.metadata().unwrap().size, before.get_size() as usize);

        let remounted = Ext2FileSystem::new(device.clone()).unwrap();
        assert_eq!(
            remounted
                .read_inode(old.id() as u32)
                .unwrap()
                .get_links_count(),
            2
        );
        assert_eq!(
            remounted
                .read_inode(new.id() as u32)
                .unwrap()
                .get_links_count(),
            3
        );
        assert_eq!(
            remounted
                .read_inode(child.id() as u32)
                .unwrap()
                .get_links_count(),
            2
        );
        assert_eq!(remounted.read_block_cached(block).unwrap(), expected);

        // A rename within one parent must leave '..' and both link counts alone.
        fs.rename(&new, &"moved".to_string(), &new, &"renamed".to_string())
            .unwrap();
        let remounted = Ext2FileSystem::new(device).unwrap();
        assert_eq!(
            remounted
                .read_inode(new.id() as u32)
                .unwrap()
                .get_links_count(),
            3
        );
        assert_eq!(remounted.read_block_cached(block).unwrap(), expected);
    }
}

#[cfg(feature = "abi-linux")]
#[test_case]
fn ext2_fd_chmod_chown_preserve_grown_directory_and_regular_file_sizes() {
    use crate::abi::linux::generic::{
        LinuxAbi,
        fs::{sys_fchmod, sys_fchown},
    };
    use crate::fs::vfs_v2::core::VfsFileObject;
    use crate::task::{Task, TaskType, clear_mock_current_task, set_mock_current_task};

    let (device, fs) = inode_group_fixture(1, false);
    let root = fs.root_node();
    let directory = fs
        .create(&root, &"dir".to_string(), FileType::Directory, 0o755)
        .unwrap();
    let regular = fs
        .create(&root, &"file".to_string(), FileType::RegularFile, 0o644)
        .unwrap();
    let task = Arc::new(Task::new("ext2-fd-metadata".into(), 0, TaskType::User));
    let vfs = Arc::new(crate::fs::VfsManager::new_with_root(fs.clone()));
    task.set_vfs(vfs.clone());
    set_mock_current_task(task.clone());
    let mut abi = LinuxAbi::default();
    let mut descriptors = Vec::new();
    for path in ["/dir", "/file"] {
        let object = vfs.open(path, 0).unwrap();
        let node = object
            .as_file()
            .unwrap()
            .as_any()
            .downcast_ref::<VfsFileObject>()
            .unwrap()
            .get_vfs_entry()
            .node();
        let handle = task.handle_table.insert(object).unwrap();
        descriptors.push((abi.allocate_fd(handle).unwrap(), handle, node));
    }
    // Open descriptors precede the size change, reproducing stale-snapshot risks.
    for index in 0..6 {
        let name = format!("{index}{}", "x".repeat(240));
        fs.create(&directory, &name, FileType::RegularFile, 0o644)
            .unwrap();
    }
    let file = fs.open(&regular, 0).unwrap();
    file.write_at(0, b"metadata must preserve file contents")
        .unwrap();
    file.sync().unwrap();
    drop(file);

    let mut frame = crate::abi::linux::generic::test_support::syscall_frame(&task);
    for (fd, handle, node) in descriptors {
        let before = fs.read_inode(node.id() as u32).unwrap();
        assert!(before.get_size() > 0);
        if node.is_directory().unwrap() {
            assert!(before.get_size() > 1024);
        }
        frame.set_arg(0, fd);
        frame.set_arg(1, 0o700);
        assert_eq!(sys_fchmod(&mut abi, &mut frame), 0);
        frame.set_arg(0, fd);
        frame.set_arg(1, 10001);
        frame.set_arg(2, 10002);
        assert_eq!(sys_fchown(&mut abi, &mut frame), 0);
        let remounted = Ext2FileSystem::new(device.clone()).unwrap();
        let after = remounted.read_inode(node.id() as u32).unwrap();
        assert_eq!(after.get_size(), before.get_size());
        assert_eq!(after.get_blocks(), before.get_blocks());
        let before_blocks = before.block;
        let after_blocks = after.block;
        assert_eq!(after_blocks, before_blocks);
        assert_eq!(after.native_owner().principal.0, 10001);
        assert_eq!(after.native_owner().group.0, 10002);
        assert_eq!(
            task.handle_table
                .get(handle)
                .unwrap()
                .as_file()
                .unwrap()
                .metadata()
                .unwrap()
                .size,
            before.get_size() as usize
        );
    }
    drop(abi);
    clear_mock_current_task();
    crate::mem::page_cache::PageCacheManager::global().invalidate(
        crate::fs::vfs_v2::cache::CacheId::new((fs.fs_id().get() << 32) | regular.id()),
    );
}

#[test_case]
fn ext2_staged_cross_parent_swap_updates_each_directory_back_reference() {
    for other_type in [FileType::Directory, FileType::RegularFile] {
        let (device, fs) = inode_group_fixture(1, false);
        let root = fs.root_node();
        let old = fs
            .create(&root, &"old".to_string(), FileType::Directory, 0o755)
            .unwrap();
        let new = fs
            .create(&root, &"new".to_string(), FileType::Directory, 0o755)
            .unwrap();
        let left = fs
            .create(&old, &"entry".to_string(), FileType::Directory, 0o755)
            .unwrap();
        let right = fs
            .create(&new, &"entry".to_string(), other_type.clone(), 0o755)
            .unwrap();
        let vfs = crate::fs::VfsManager::new_with_root(fs.clone());

        // There is no native exchange callback. Exercise a userspace fallback
        // swap through the actual VFS rename route, including a dir/file swap.
        vfs.rename("/old/entry", "/old/stage").unwrap();
        vfs.rename("/new/entry", "/old/entry").unwrap();
        vfs.rename("/old/stage", "/new/entry").unwrap();
        assert_eq!(
            vfs.resolve_path("/old/entry").unwrap().0.node().id(),
            right.id()
        );
        assert_eq!(
            vfs.resolve_path("/new/entry").unwrap().0.node().id(),
            left.id()
        );
        let remounted = Ext2FileSystem::new(device).unwrap();
        assert_eq!(
            remounted
                .read_inode(old.id() as u32)
                .unwrap()
                .get_links_count(),
            if other_type == FileType::Directory {
                3
            } else {
                2
            }
        );
        assert_eq!(
            remounted
                .read_inode(new.id() as u32)
                .unwrap()
                .get_links_count(),
            3
        );
        for (node, expected_parent) in [(&left, new.id()), (&right, old.id())] {
            if node.is_directory().unwrap() {
                let inode = remounted.read_inode(node.id() as u32).unwrap();
                let entries = remounted.read_directory_entries(&inode).unwrap();
                let parent = entries.iter().find(|entry| entry.name == "..").unwrap();
                assert_eq!(parent.entry.get_inode(), expected_parent as u32);
                assert_eq!(inode.get_links_count(), 2);
            }
        }
    }
}

#[cfg(feature = "abi-linux")]
#[test_case]
fn ext2_unsupported_rename_exchange_syscall_preserves_both_entries() {
    use crate::abi::linux::generic::{LinuxAbi, errno, fs::sys_renameat2};
    use crate::task::{Task, TaskType, clear_mock_current_task, set_mock_current_task};
    let (device, fs) = inode_group_fixture(1, false);
    let root = fs.root_node();
    let left = fs
        .create(&root, &"left".to_string(), FileType::Directory, 0o755)
        .unwrap();
    let right = fs
        .create(&root, &"right".to_string(), FileType::RegularFile, 0o644)
        .unwrap();
    let task = Arc::new(Task::new(
        "ext2-exchange-unsupported".into(),
        0,
        TaskType::User,
    ));
    task.set_vfs(Arc::new(crate::fs::VfsManager::new_with_root(fs.clone())));
    let mut frame = crate::abi::linux::generic::test_support::syscall_frame(&task);
    set_mock_current_task(task);
    frame.set_arg(4, 2); // RENAME_EXCHANGE is rejected before pathname access.
    assert_eq!(
        sys_renameat2(&mut LinuxAbi::default(), &mut frame),
        errno::to_result(errno::ENOSYS)
    );
    clear_mock_current_task();
    let remounted = Ext2FileSystem::new(device).unwrap();
    assert_eq!(
        remounted
            .lookup(&remounted.root_node(), &"left".to_string())
            .unwrap()
            .id(),
        left.id()
    );
    assert_eq!(
        remounted
            .lookup(&remounted.root_node(), &"right".to_string())
            .unwrap()
            .id(),
        right.id()
    );
    assert_eq!(remounted.read_inode(2).unwrap().get_links_count(), 3);
}

/// Full first group and a free inode group, optionally beyond the first GDT block.
fn inode_group_fixture(group: u32, partial: bool) -> (Arc<MockBlockDevice>, Arc<Ext2FileSystem>) {
    let device = Arc::new(create_test_ext2_device());
    let write = |block: usize, buffer: Vec<u8>| {
        let results = device.submit_requests(vec![Box::new(BlockIORequest {
            request_type: BlockIORequestType::Write,
            sector: block * 2,
            sector_count: 2,
            head: 0,
            cylinder: 0,
            buffer,
        })]);
        assert!(results[0].result.is_ok());
    };
    let mut sb = vec![0; 1024];
    let total = if partial { 32 * 32 + 2 } else { 33 * 32 };
    for (offset, value) in [
        (0, total),
        (4, 33 * 128 + 1),
        (12, 100),
        (16, if partial { 2 } else { 32 }),
        (20, 1),
        (32, 128),
        (40, 32),
        (76, 1),
        (84, 11),
    ] {
        sb[offset..offset + 4].copy_from_slice(&u32::to_le_bytes(value));
    }
    sb[56..58].copy_from_slice(&EXT2_SUPER_MAGIC.to_le_bytes());
    sb[88..90].copy_from_slice(&128_u16.to_le_bytes());
    write(1, sb);
    let mut descriptors = vec![0; 2048];
    for (g, bitmap, table, free_blocks, free_inodes, dirs) in [
        (0, 7_u32, 10_u32, 100_u16, 0_u16, 1_u16),
        (
            group,
            group * 128 + 3,
            group * 128 + 4,
            0,
            if partial { 2 } else { 32 },
            0,
        ),
    ] {
        let offset = g as usize * 32;
        descriptors[offset..offset + 4].copy_from_slice(&6_u32.to_le_bytes());
        descriptors[offset + 4..offset + 8].copy_from_slice(&bitmap.to_le_bytes());
        descriptors[offset + 8..offset + 12].copy_from_slice(&table.to_le_bytes());
        descriptors[offset + 12..offset + 14].copy_from_slice(&free_blocks.to_le_bytes());
        descriptors[offset + 14..offset + 16].copy_from_slice(&free_inodes.to_le_bytes());
        descriptors[offset + 16..offset + 18].copy_from_slice(&dirs.to_le_bytes());
    }
    write(2, descriptors[..1024].to_vec());
    write(3, descriptors[1024..].to_vec());
    let mut bitmap = vec![0; 1024];
    bitmap[..4].fill(0xff);
    write(6, bitmap);
    let fs = Ext2FileSystem::new(device.clone()).unwrap();
    let mut root = Ext2Inode::empty();
    root.mode = (EXT2_S_IFDIR | 0o755).to_le();
    root.links_count = 2_u16.to_le();
    root.size = 1024_u32.to_le();
    root.blocks = 2_u32.to_le();
    root.block[0] = 20_u32.to_le();
    fs.write_inode(2, &root).unwrap();
    let mut directory = vec![0; 1024];
    for (offset, length, name) in [(0, 12_u16, "."), (12, 1012_u16, "..")] {
        directory[offset..offset + 4].copy_from_slice(&2_u32.to_le_bytes());
        directory[offset + 4..offset + 6].copy_from_slice(&length.to_le_bytes());
        directory[offset + 6] = name.len() as u8;
        directory[offset + 7] = 2;
        directory[offset + 8..offset + 8 + name.len()].copy_from_slice(name.as_bytes());
    }
    fs.write_block_cached(20, &directory).unwrap();
    (device, fs)
}

#[test_case]
fn ext2_allocates_first_inode_of_next_group_and_persists_it() {
    let (device, fs) = inode_group_fixture(1, false);
    let inode_number = fs.allocate_inode().unwrap();
    assert_eq!(inode_number, 33);
    let mut inode = Ext2Inode::empty();
    inode.mode = (EXT2_S_IFREG | 0o600).to_le();
    inode.links_count = 1_u16.to_le();
    fs.write_inode(inode_number, &inode).unwrap();
    let remounted = Ext2FileSystem::new(device).unwrap();
    assert_eq!(
        remounted.read_inode(33).unwrap().get_mode(),
        EXT2_S_IFREG | 0o600
    );
    let free = remounted
        .read_group_descriptor(1)
        .unwrap()
        .free_inodes_count;
    assert_eq!(u16::from_le(free), 31);
    let free = remounted
        .read_group_descriptor(0)
        .unwrap()
        .free_inodes_count;
    assert_eq!(free, 0);
}

#[test_case]
fn ext2_late_inode_group_respects_final_bounds_and_reuses_freed_inode() {
    let (device, fs) = inode_group_fixture(32, true);
    assert_eq!(fs.allocate_inode().unwrap(), 1025);
    assert_eq!(fs.allocate_inode().unwrap(), 1026);
    assert_eq!(
        fs.allocate_inode().unwrap_err().kind,
        FileSystemErrorKind::NoSpace
    );
    let mut inode = Ext2Inode::empty();
    inode.mode = (EXT2_S_IFREG | 0o644).to_le();
    inode.links_count = 1_u16.to_le();
    fs.write_inode(1025, &inode).unwrap();
    let remounted = Ext2FileSystem::new(device).unwrap();
    assert_eq!(
        remounted.read_inode(1025).unwrap().get_mode(),
        EXT2_S_IFREG | 0o644
    );
    remounted.free_inode(1025).unwrap();
    assert_eq!(remounted.allocate_inode().unwrap(), 1025);
    assert_eq!(
        remounted.allocate_inode().unwrap_err().kind,
        FileSystemErrorKind::NoSpace
    );
}

#[test_case]
fn ext2_directory_creation_accounts_for_inode_group_beyond_first_gdt_block() {
    let (device, fs) = inode_group_fixture(32, true);
    fs.create(
        &fs.root_node(),
        &"late-dir".to_string(),
        FileType::Directory,
        0,
    )
    .unwrap();
    let remounted = Ext2FileSystem::new(device).unwrap();
    let dir = remounted
        .lookup(&remounted.root_node(), &"late-dir".to_string())
        .unwrap();
    assert_eq!(dir.file_type().unwrap(), FileType::Directory);
    assert_eq!(remounted.read_inode(1025).unwrap().get_links_count(), 2);
    let count = remounted.read_group_descriptor(32).unwrap().used_dirs_count;
    assert_eq!(u16::from_le(count), 1);
    let count = remounted.read_group_descriptor(0).unwrap().used_dirs_count;
    assert_eq!(u16::from_le(count), 1);
}

mod inode_table_request_tests {
    use super::*;
    use crate::device::block::BlockDevice;
    use crate::device::{Device, DeviceType};
    use crate::object::capability::selectable::{ReadyInterest, SelectWaitOutcome, Selectable};
    use crate::object::capability::{ControlOps, MemoryMappingOps};
    use core::sync::atomic::{AtomicUsize, Ordering};

    const INODE_TABLE_BLOCK: u64 = 5;
    const TARGET_INODE: u32 = 2;
    const NEIGHBOR_INODE_OFFSET: usize = 512;

    fn raw_block_request(
        request_type: BlockIORequestType,
        block: u64,
        buffer: Vec<u8>,
    ) -> Box<BlockIORequest> {
        Box::new(BlockIORequest {
            request_type,
            sector: block as usize * 2,
            sector_count: 2,
            head: 0,
            cylinder: 0,
            buffer,
        })
    }

    fn read_mock_block(device: &MockBlockDevice, block: u64) -> Vec<u8> {
        let mut results = device.submit_requests(vec![raw_block_request(
            BlockIORequestType::Read,
            block,
            vec![0; 1024],
        )]);
        assert_eq!(results.len(), 1);
        let result = results.remove(0);
        assert!(result.result.is_ok());
        result.request.buffer
    }

    fn write_mock_block(device: &MockBlockDevice, block: u64, buffer: Vec<u8>) {
        let results = device.submit_requests(vec![raw_block_request(
            BlockIORequestType::Write,
            block,
            buffer,
        )]);
        assert_eq!(results.len(), 1);
        assert!(results[0].result.is_ok());
    }

    /// Four 256-byte inode slots share each table block in this fixture.
    fn create_extended_inode_device() -> Arc<MockBlockDevice> {
        let device = Arc::new(create_test_ext2_device());

        let mut superblock = read_mock_block(&device, 1);
        superblock[88..90].copy_from_slice(&256_u16.to_le_bytes());
        write_mock_block(&device, 1, superblock);

        let mut descriptors = vec![0; 1024];
        descriptors[0..4].copy_from_slice(&3_u32.to_le_bytes());
        descriptors[4..8].copy_from_slice(&4_u32.to_le_bytes());
        descriptors[8..12].copy_from_slice(&(INODE_TABLE_BLOCK as u32).to_le_bytes());
        descriptors[12..14].copy_from_slice(&100_u16.to_le_bytes());
        descriptors[14..16].copy_from_slice(&2000_u16.to_le_bytes());
        write_mock_block(&device, 2, descriptors);

        let mut table = vec![0x66; 1024];
        table[256..384].fill(0x11); // inode 2 first 128 bytes
        table[384..512].fill(0x5a); // inode 2 extended tail
        table[512..640].fill(0x33); // neighboring inode 3
        table[640..768].fill(0xc3); // inode 3 extended tail
        table[768..896].fill(0x44); // inode 4
        table[896..1024].fill(0x7d); // inode 4 extended tail
        write_mock_block(&device, INODE_TABLE_BLOCK, table);
        device
    }

    fn inode_with_mode(mode: u16) -> Ext2Inode {
        let mut inode = Ext2Inode::empty();
        inode.mode = mode.to_le();
        inode.links_count = 1_u16.to_le();
        inode
    }

    static INODE_TABLE_LOCK_OBSERVATIONS: AtomicUsize = AtomicUsize::new(0);

    fn observe_table_lock(fs: &Ext2FileSystem, block: u64) {
        assert_eq!(block, INODE_TABLE_BLOCK);
        assert!(fs.get_inode_table_block_lock(block).try_lock().is_none());
        INODE_TABLE_LOCK_OBSERVATIONS.fetch_add(1, Ordering::SeqCst);
    }

    #[test_case]
    fn ext2_write_inode_preserves_neighbor_inode_and_extended_tail() {
        let device = create_extended_inode_device();
        let fs = Ext2FileSystem::new(device.clone()).unwrap();
        let inode = inode_with_mode(EXT2_S_IFREG | 0o640);
        INODE_TABLE_LOCK_OBSERVATIONS.store(0, Ordering::SeqCst);
        *fs.before_inode_table_write.lock() = Some(observe_table_lock);

        fs.write_inode(TARGET_INODE, &inode).unwrap();
        *fs.before_inode_table_write.lock() = None;

        assert_eq!(INODE_TABLE_LOCK_OBSERVATIONS.load(Ordering::SeqCst), 1);
        let block = read_mock_block(&device, INODE_TABLE_BLOCK);
        let expected = unsafe {
            core::slice::from_raw_parts(
                &inode as *const Ext2Inode as *const u8,
                core::mem::size_of::<Ext2Inode>(),
            )
        };
        assert_eq!(&block[256..384], expected);
        assert!(block[384..512].iter().all(|byte| *byte == 0x5a));
        assert!(
            block[NEIGHBOR_INODE_OFFSET..NEIGHBOR_INODE_OFFSET + 128]
                .iter()
                .all(|byte| *byte == 0x33)
        );
        assert!(block[640..768].iter().all(|byte| *byte == 0xc3));
        assert!(block[768..896].iter().all(|byte| *byte == 0x44));
        assert!(block[896..1024].iter().all(|byte| *byte == 0x7d));
    }

    #[test_case]
    fn ext2_write_inode_leaves_unrelated_queued_request_queued() {
        let device = create_extended_inode_device();
        let fs = Ext2FileSystem::new(device.clone()).unwrap();
        device.enqueue_request(raw_block_request(
            BlockIORequestType::Write,
            300,
            vec![0x4f; 1024],
        ));

        fs.write_inode(TARGET_INODE, &inode_with_mode(EXT2_S_IFREG | 0o600))
            .unwrap();

        let queued = device.process_requests();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].request.request_type, BlockIORequestType::Write);
        assert_eq!(queued[0].request.sector, 600);
        assert!(queued[0].result.is_ok());
        assert!(
            read_mock_block(&device, 300)
                .iter()
                .all(|byte| *byte == 0x4f)
        );

        let block = read_mock_block(&device, INODE_TABLE_BLOCK);
        assert_eq!(
            u16::from_le_bytes(block[256..258].try_into().unwrap()),
            EXT2_S_IFREG | 0o600
        );
        assert!(block[384..512].iter().all(|byte| *byte == 0x5a));
        assert!(
            block[NEIGHBOR_INODE_OFFSET..NEIGHBOR_INODE_OFFSET + 128]
                .iter()
                .all(|byte| *byte == 0x33)
        );
    }

    struct FailingTableReadDevice {
        inner: Arc<MockBlockDevice>,
        fail_read_sector: usize,
        fail_write_sector: Option<usize>,
        writes: AtomicUsize,
    }

    impl FailingTableReadDevice {
        fn new(inner: Arc<MockBlockDevice>, fail_read_sector: usize) -> Self {
            Self {
                inner,
                fail_read_sector,
                fail_write_sector: None,
                writes: AtomicUsize::new(0),
            }
        }
    }

    impl Device for FailingTableReadDevice {
        fn device_type(&self) -> DeviceType {
            DeviceType::Block
        }

        fn name(&self) -> &'static str {
            "failing-inode-table-read"
        }

        fn as_any(&self) -> &dyn core::any::Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn core::any::Any {
            self
        }

        fn as_block_device(&self) -> Option<&dyn BlockDevice> {
            Some(self)
        }

        fn into_block_device(self: Arc<Self>) -> Option<Arc<dyn BlockDevice>> {
            Some(self)
        }
    }

    impl ControlOps for FailingTableReadDevice {}

    impl MemoryMappingOps for FailingTableReadDevice {
        fn get_mapping_info(
            &self,
            _offset: usize,
            _length: usize,
        ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
            Err("Memory mapping not supported")
        }

        fn supports_mmap(&self) -> bool {
            false
        }
    }

    impl Selectable for FailingTableReadDevice {
        fn wait_until_ready(
            &self,
            _interest: ReadyInterest,
            _trapframe: &mut crate::arch::Trapframe,
            _timeout_ns: Option<u64>,
            _min_wait_ns: u64,
        ) -> SelectWaitOutcome {
            SelectWaitOutcome::Ready
        }
    }

    impl BlockDevice for FailingTableReadDevice {
        fn get_disk_name(&self) -> &'static str {
            self.inner.get_disk_name()
        }

        fn get_disk_size(&self) -> usize {
            self.inner.get_disk_size()
        }

        fn enqueue_request(&self, request: Box<BlockIORequest>) {
            self.inner.enqueue_request(request);
        }

        fn process_requests(&self) -> Vec<crate::device::block::request::BlockIOResult> {
            self.inner.process_requests()
        }

        fn submit_requests(
            &self,
            requests: Vec<Box<BlockIORequest>>,
        ) -> Vec<crate::device::block::request::BlockIOResult> {
            let mut results = Vec::with_capacity(requests.len());
            for request in requests {
                if (request.request_type == BlockIORequestType::Read
                    && request.sector == self.fail_read_sector)
                    || (request.request_type == BlockIORequestType::Write
                        && Some(request.sector) == self.fail_write_sector)
                {
                    results.push(crate::device::block::request::BlockIOResult {
                        request,
                        result: Err("injected inode table I/O failure"),
                    });
                    continue;
                }
                if request.request_type == BlockIORequestType::Write {
                    self.writes.fetch_add(1, Ordering::SeqCst);
                }
                let mut inner_results = self.inner.submit_requests(vec![request]);
                assert_eq!(inner_results.len(), 1);
                results.push(inner_results.remove(0));
            }
            results
        }
    }

    #[test_case]
    fn ext2_write_inode_read_failure_does_not_write() {
        let device = create_extended_inode_device();
        let before = read_mock_block(&device, INODE_TABLE_BLOCK);
        let failing = Arc::new(FailingTableReadDevice::new(
            device.clone(),
            INODE_TABLE_BLOCK as usize * 2,
        ));
        let fs = Ext2FileSystem::new(failing.clone()).unwrap();

        let error = fs
            .write_inode(TARGET_INODE, &inode_with_mode(EXT2_S_IFREG | 0o644))
            .unwrap_err();
        assert_eq!(error.kind, FileSystemErrorKind::IoError);
        assert_eq!(failing.writes.load(Ordering::SeqCst), 0);
        assert_eq!(read_mock_block(&device, INODE_TABLE_BLOCK), before);
    }

    #[test_case]
    fn ext2_shrink_inode_write_failure_never_frees_reachable_blocks() {
        let device = create_extended_inode_device();
        let fs = Ext2FileSystem::new(device.clone()).unwrap();
        let mut inode = inode_with_mode(EXT2_S_IFREG | 0o600);
        inode.size = (14 * 1024_u32).to_le();
        inode.blocks = 8_u32.to_le();
        inode.block[0] = 300_u32.to_le();
        inode.block[12] = 600_u32.to_le();
        let mut table = vec![0; 1024];
        table[..4].copy_from_slice(&612_u32.to_le_bytes());
        table[4..8].copy_from_slice(&613_u32.to_le_bytes());
        write_mock_block(&device, 600, table);
        write_mock_block(&device, 3, vec![0xff; 1024]);
        fs.write_inode(TARGET_INODE, &inode).unwrap();
        let before_bitmap = read_mock_block(&device, 3);
        let failing = Arc::new(FailingTableReadDevice {
            inner: device.clone(),
            fail_read_sector: usize::MAX,
            fail_write_sector: Some(INODE_TABLE_BLOCK as usize * 2),
            writes: AtomicUsize::new(0),
        });
        let failing_fs = Ext2FileSystem::new(failing).unwrap();
        assert!(
            failing_fs
                .truncate_inode_locked(TARGET_INODE, 14 * 1024, 13 * 1024)
                .is_err()
        );
        // The indirect-table edit succeeded before the inode write failed.
        // Its detached tail may leak, but every bitmap bit must remain set.
        assert!(
            read_mock_block(&device, 600)[4..8]
                .iter()
                .all(|byte| *byte == 0)
        );
        assert_eq!(read_mock_block(&device, 3), before_bitmap);
        let remounted = Ext2FileSystem::new(device).unwrap();
        let inode = remounted.read_inode(TARGET_INODE).unwrap();
        assert_eq!(inode.get_size(), 14 * 1024);
        assert_eq!(remounted.get_inode_block(&inode, 12).unwrap(), 612);
    }
}

#[cfg(feature = "abi-linux")]
#[test_case]
fn ext2_dac_native_and_linux_open_survive_remount() {
    use crate::{
        abi::linux::generic::{LinuxAbi, fs as linux, test_support},
        fs::{VfsManager, vfs_v2::descriptor},
        library::std::usercopy::{copy_from_user, copy_to_user},
        shield::identity::{Credentials, Group, Identities, Principal},
        task::{Task, TaskType, clear_mock_current_task, set_mock_current_task},
    };
    use scarlet_abi::fs::{VFS_O_CREAT, VFS_O_EXCL, VFS_O_RDWR, VFS_O_TRUNC};

    fn user(uid: u32, gid: u32, groups: &[Group]) -> Credentials {
        let mut c = Credentials::bootstrap();
        c.set_principals(Identities::all(Principal(uid))).unwrap();
        c.set_groups(Identities::all(Group(gid))).unwrap();
        c.set_supplementary(groups.to_vec()).unwrap();
        c.set_authority(0, 0).unwrap();
        c
    }
    const PATH: usize = 0x20000;
    const DATA: usize = PATH + 128;
    let (device, fs) = inode_group_fixture(1, false);
    let view = Arc::new(VfsManager::new_with_root(fs));
    let task = Arc::new(Task::new("ext2-dac".into(), 0, TaskType::User));
    task.set_vfs(view.clone());
    set_mock_current_task(task.clone());
    view.create_file_with_mode("/shared", FileType::Directory, 0o777)
        .unwrap();
    let a = user(70001, 80001, &[]);
    let b = user(70002, 80002, &[]);
    let member = user(70002, 80002, &[Group(80001)]);
    *task.credentials.write() = a.clone();
    view.create_dir("/shared/a").unwrap();
    let mut frame = test_support::syscall_frame(&task);
    task.allocate_stack_pages(PATH, 1).unwrap();
    let mut abi = LinuxAbi::default();
    abi.umask = 0;
    let denied = (-13isize) as usize;
    let open = |linux_abi: bool,
                path: &str,
                flags: u32,
                mode: u32,
                abi: &mut LinuxAbi,
                frame: &mut crate::arch::Trapframe| {
        copy_to_user(&task, PATH, format!("{path}\0").as_bytes()).unwrap();
        frame.set_arg(0, (-100isize) as usize);
        frame.set_arg(1, PATH);
        frame.set_arg(2, flags as usize);
        frame.set_arg(3, mode as usize);
        if linux_abi {
            linux::sys_openat(abi, frame)
        } else {
            descriptor::sys_vfs_open_at(frame)
        }
    };
    for (linux_abi, path, mode) in [
        (false, "/shared/a/private", 0o600),
        (true, "/shared/a/group", 0o640),
    ] {
        let fd = open(
            linux_abi,
            path,
            VFS_O_CREAT | VFS_O_EXCL | VFS_O_RDWR,
            mode,
            &mut abi,
            &mut frame,
        );
        assert!((fd as isize) >= 0, "create {path}: {fd}");
        copy_to_user(&task, DATA, b"secret").unwrap();
        frame.set_arg(0, fd);
        frame.set_arg(1, DATA);
        frame.set_arg(2, 6);
        assert_eq!(
            if linux_abi {
                linux::sys_write(&mut abi, &mut frame)
            } else {
                descriptor::sys_stream_write_with_status(&mut frame)
            },
            6
        );
        let handle = if linux_abi {
            abi.remove_fd(fd).unwrap()
        } else {
            fd as u32
        };
        task.handle_table
            .get(handle)
            .unwrap()
            .as_file()
            .unwrap()
            .sync()
            .unwrap();
        task.handle_table.remove(handle);
    }
    // Use the Scarlet editing API; both ABIs consult the persisted inode grant.
    const ACL_USER: u32 = 91001;
    let share = open(false, "/shared/a/private", 0, 0, &mut abi, &mut frame);
    let mut acl = [1, 0, 4, 0, 0, 0, 0, 0];
    acl[4..].copy_from_slice(&ACL_USER.to_le_bytes());
    copy_to_user(&task, DATA, &acl).unwrap();
    frame.set_arg(0, share);
    frame.set_arg(1, 1);
    frame.set_arg(2, DATA);
    frame.set_arg(3, acl.len());
    assert_eq!(crate::shield::syscall::sys_shield_file_acl(&mut frame), 0);
    task.handle_table.remove(share as u32);
    drop(view);
    let view = Arc::new(VfsManager::new_with_root(
        Ext2FileSystem::new(device).unwrap(),
    ));
    task.set_vfs(view.clone());
    for (path, mode) in [("/shared/a/private", 0o600), ("/shared/a/group", 0o640)] {
        let stat = linux::LinuxStat::from_metadata(&view.metadata(path).unwrap());
        assert_eq!(
            (stat.st_uid, stat.st_gid, stat.st_mode & 0o7777),
            (70001, 80001, mode)
        );
        for linux_abi in [false, true] {
            for (identity, allowed) in [(&a, true), (&b, false), (&member, mode == 0o640)] {
                *task.credentials.write() = identity.clone();
                let fd = open(linux_abi, path, 0, 0, &mut abi, &mut frame);
                if !allowed {
                    assert_eq!(fd, denied);
                    assert_eq!(
                        open(
                            linux_abi,
                            path,
                            VFS_O_CREAT | VFS_O_RDWR | VFS_O_TRUNC,
                            0,
                            &mut abi,
                            &mut frame
                        ),
                        denied
                    );
                    continue;
                }
                assert!((fd as isize) >= 0);
                copy_to_user(&task, DATA, &[0; 6]).unwrap();
                frame.set_arg(0, fd);
                frame.set_arg(1, DATA);
                frame.set_arg(2, 6);
                assert_eq!(
                    if linux_abi {
                        linux::sys_read(&mut abi, &mut frame)
                    } else {
                        descriptor::sys_stream_read_with_status(&mut frame)
                    },
                    6
                );
                let mut out = [0; 6];
                copy_from_user(&task, DATA, &mut out).unwrap();
                assert_eq!(&out, b"secret");
                let h = if linux_abi {
                    abi.remove_fd(fd).unwrap()
                } else {
                    fd as u32
                };
                let object = task.handle_table.get(h).unwrap();
                let file = object.as_file().unwrap();
                assert!(file.truncate(0).is_err());
                assert!(file.check_image_execution().is_err());
                task.handle_table.remove(h);
            }
        }
    }
    *task.credentials.write() = user(ACL_USER, 91002, &[]);
    for linux_abi in [false, true] {
        let fd = open(linux_abi, "/shared/a/private", 0, 0, &mut abi, &mut frame);
        assert!((fd as isize) >= 0);
        task.handle_table.remove(if linux_abi {
            abi.remove_fd(fd).unwrap()
        } else {
            fd as u32
        });
        assert_eq!(
            open(
                linux_abi,
                "/shared/a/private",
                VFS_O_RDWR,
                0,
                &mut abi,
                &mut frame
            ),
            denied
        );
    }
    let retained = view.open("/shared/a/private", 0).unwrap();
    let node = view.resolve_path("/shared/a/private").unwrap().0.node();
    assert!(
        node.remove_xattr(scarlet_abi::shield::FILE_ACCESS_ACL)
            .is_err()
    );
    *task.credentials.write() = a.clone();
    node.remove_xattr(scarlet_abi::shield::FILE_ACCESS_ACL)
        .unwrap();
    *task.credentials.write() = user(ACL_USER, 91002, &[]);
    assert!(view.open("/shared/a/private", 0).is_err());
    let mut contents = [0; 6];
    assert_eq!(retained.as_file().unwrap().read(&mut contents).unwrap(), 6);
    assert_eq!(&contents, b"secret");
    *task.credentials.write() = b;
    assert!(view.chmod("/shared/a/private", 0o666).is_err());
    assert!(view.remove("/shared/a/private").is_err());
    assert!(
        view.create_file("/shared/a/new", FileType::RegularFile)
            .is_err()
    );
    assert!(view.rename("/shared/a/private", "/shared/moved").is_err());
    *task.credentials.write() = a.clone();
    assert_eq!(view.metadata("/shared/a/private").unwrap().size, 6);
    assert!(view.metadata("/shared/a/new").is_err());
    assert!(view.metadata("/shared/moved").is_err());
    view.chmod("/shared/a/private", 0o100).unwrap();
    assert!(view.open("/shared/a/private", 0).is_err());
    assert!(
        view.open_executable("/shared/a/private")
            .unwrap()
            .as_file()
            .unwrap()
            .check_image_execution()
            .is_ok()
    );
    view.create_file_with_mode("/shared/b", FileType::RegularFile, 0o600)
        .unwrap();
    *task.credentials.write() = member.clone();
    assert!(view.open_executable("/shared/a/private").is_err());
    assert!(view.rename("/shared/b", "/shared/a/private").is_err());
    assert!(view.metadata("/shared/b").is_ok());
    assert_eq!(view.metadata("/shared/a/private").unwrap().size, 6);
    *task.credentials.write() = a;
    view.chmod("/shared/a", 0o700).unwrap();
    *task.credentials.write() = member;
    for path in ["/shared/a/group", "/shared/a/../a/group"] {
        for linux_abi in [false, true] {
            assert_eq!(open(linux_abi, path, 0, 0, &mut abi, &mut frame), denied);
        }
    }
    clear_mock_current_task();
}

#[test_case]
fn clock_cache_keeps_a_used_entry_over_unused_ones() {
    let mut cache = super::ClockCache::new(4);
    for key in 0..4u64 {
        cache.insert(key, key);
    }
    // Full: the first eviction sweeps every new entry once, then takes 0.
    cache.insert(4, 4);
    assert_eq!(cache.get(0), None);
    // 2 is used; the next two insertions take the unused 1 and 3 instead.
    assert_eq!(cache.get(2), Some(&2));
    cache.insert(5, 5);
    cache.insert(6, 6);
    assert_eq!(cache.get(1), None);
    assert_eq!(cache.get(3), None);
    assert_eq!(cache.get(2), Some(&2));
    assert_eq!(cache.len(), 4);
}

#[test_case]
fn clock_cache_keeps_entries_inserted_after_it_filled() {
    let mut cache = super::ClockCache::new(8);
    for key in 0..64u64 {
        cache.insert(key, key);
        assert_eq!(cache.get(key), Some(&key));
        assert!(cache.len() <= 8);
    }
    assert_eq!(cache.len(), 8);
}

#[test_case]
fn clock_cache_reuses_a_removed_slot() {
    let mut cache = super::ClockCache::new(2);
    cache.insert(1u64, 1u32);
    cache.insert(2, 2);
    cache.remove(1);
    assert_eq!(cache.len(), 1);
    // The freed slot takes the new entry; nothing is evicted.
    cache.insert(3, 3);
    assert_eq!(cache.get(2), Some(&2));
    assert_eq!(cache.get(3), Some(&3));
    assert_eq!(cache.len(), 2);
}
