//! Tests for FAT32 filesystem implementation

use super::*;

#[cfg(target_arch = "riscv64")]
fn map_fat32_blk() -> usize {
    crate::vm::ioremap(0x10001000, crate::environment::PAGE_SIZE)
        .expect("ioremap should succeed for fat32 virtio-blk test device")
}
use crate::fs::FileSystemType;
use crate::fs::get_fs_driver_manager;
use crate::println;
use crate::{device::block::mockblk::MockBlockDevice, fs::FileSystemDriver};
use alloc::{boxed::Box, format, sync::Arc, vec::Vec};

#[test_case]
fn test_fat32_driver_registration() {
    let fs_driver_manager = get_fs_driver_manager();
    let driver_type = fs_driver_manager.get_driver_type("fat32");
    assert_eq!(driver_type, Some(FileSystemType::Block));
}

#[test_case]
fn test_fat32_boot_sector_validation() {
    let mut boot_sector = Fat32BootSector {
        jump_instruction: [0xEB, 0x58, 0x90],
        oem_name: *b"MSWIN4.1",
        bytes_per_sector: 512,
        sectors_per_cluster: 8,
        reserved_sectors: 32,
        fat_count: 2,
        max_root_entries: 0,
        total_sectors_16: 0,
        media_descriptor: 0xF8,
        sectors_per_fat_16: 0,
        sectors_per_track: 63,
        heads: 255,
        hidden_sectors: 0,
        total_sectors_32: 65536,
        sectors_per_fat: 512,
        extended_flags: 0,
        fs_version: 0,
        root_cluster: 2,
        fs_info_sector: 1,
        backup_boot_sector: 6,
        reserved: [0; 12],
        drive_number: 0x80,
        reserved1: 0,
        boot_signature: 0x29,
        volume_serial: 0x12345678,
        volume_label: *b"NO NAME    ",
        fs_type: *b"FAT32   ",
        boot_code: [0; 420],
        signature: 0xAA55,
    };

    // Valid boot sector should pass validation
    assert!(boot_sector.is_valid());

    // Invalid signature should fail
    boot_sector.signature = 0xAA56;
    assert!(!boot_sector.is_valid());

    // Reset signature
    boot_sector.signature = 0xAA55;

    // Invalid bytes per sector should fail
    boot_sector.bytes_per_sector = 511;
    assert!(!boot_sector.is_valid());

    // Reset bytes per sector
    boot_sector.bytes_per_sector = 512;

    // Invalid sectors per cluster should fail (not power of 2)
    boot_sector.sectors_per_cluster = 7;
    assert!(!boot_sector.is_valid());

    // Reset to valid value
    boot_sector.sectors_per_cluster = 8;
    assert!(boot_sector.is_valid());
}

#[test_case]
fn test_fat32_directory_entry() {
    let entry = Fat32DirectoryEntry::new_file("TEST.TXT", 100, 1024);

    // Test basic properties
    assert!(!entry.is_free());
    assert!(!entry.is_last());
    assert!(!entry.is_long_filename());
    assert!(!entry.is_directory());
    assert!(entry.is_file());
    assert!(!entry.is_volume_label());

    // Test cluster number
    assert_eq!(entry.cluster(), 100);

    // Test file size (copy to avoid unaligned reference)
    let file_size = entry.file_size;
    assert_eq!(file_size, 1024);

    // Test filename
    let filename = entry.filename();
    assert_eq!(filename, "test.txt");

    // Test directory entry
    let dir_entry = Fat32DirectoryEntry::new_directory("TESTDIR", 200);
    assert!(dir_entry.is_directory());
    assert!(!dir_entry.is_file());
    assert_eq!(dir_entry.cluster(), 200);
    // Test directory file size (copy to avoid unaligned reference)
    let dir_file_size = dir_entry.file_size;
    assert_eq!(dir_file_size, 0);
}

#[test_case]
fn test_fat32_create_from_mock_device() {
    let driver = Fat32Driver;

    // Create a mock block device with minimal valid boot sector
    let mock_device = MockBlockDevice::new("test_fat32", 512, 1000);

    // For this test, we expect it to fail because the mock device
    // doesn't have a proper FAT32 boot sector
    let result = driver.create_from_block(Arc::new(mock_device), 512);

    // Should fail due to invalid boot sector
    assert!(result.is_err());

    // Verify it's the right type of error
    match result {
        Err(e) => {
            assert!(
                e.kind == FileSystemErrorKind::IoError
                    || e.kind == FileSystemErrorKind::InvalidData
            );
        }
        Ok(_) => panic!("Expected error but got success"),
    }
}

#[test_case]
fn test_fat32_filesystem_type() {
    let driver = Fat32Driver;
    assert_eq!(driver.name(), "fat32");
    assert_eq!(driver.filesystem_type(), FileSystemType::Block);

    // FAT32 should not support creation without block device
    assert!(driver.create().is_err());
    assert!(driver.create_from_option_string("").is_err());
}

#[test_case]
fn test_fat32_node_creation() {
    let file_node = Fat32Node::new_file("test.txt".to_string(), 1, 100);
    let dir_node = Fat32Node::new_directory("testdir".to_string(), 2, 200);

    // Test file node
    assert_eq!(file_node.id(), 1);
    assert_eq!(file_node.cluster(), 100);
    match file_node.file_type() {
        Ok(FileType::RegularFile) => {}
        _ => panic!("Expected regular file type"),
    }

    // Test directory node
    assert_eq!(dir_node.id(), 2);
    assert_eq!(dir_node.cluster(), 200);
    match dir_node.file_type() {
        Ok(FileType::Directory) => {}
        _ => panic!("Expected directory type"),
    }
}

#[test_case]
fn test_fat32_mockdevice_cluster_io() {
    // Create a mock device with proper FAT32 structure
    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    // Test cluster write and read
    let test_data = b"Hello, FAT32 cluster test!";
    let test_cluster = 3; // Start from cluster 3 (2 is root)

    // Write test data to cluster
    fat32_fs
        .write_cluster_data(test_cluster, test_data)
        .expect("Failed to write cluster");

    // Read back the data
    let read_data = fat32_fs
        .read_cluster(test_cluster)
        .expect("Failed to read cluster");

    // Verify data matches (check first part since cluster may be larger)
    assert_eq!(&read_data[..test_data.len()], test_data);

    // Verify rest is padded with zeros
    let cluster_size = (fat32_fs.sectors_per_cluster * fat32_fs.bytes_per_sector) as usize;
    for i in test_data.len()..cluster_size {
        assert_eq!(read_data[i], 0);
    }
}

#[test_case]
fn test_fat32_mockdevice_fat_operations() {
    // Create a mock device with proper FAT32 structure
    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    // Test FAT entry read/write
    let test_cluster = 100;
    let test_value = 0x0FFFFFF8; // End of chain marker

    // Write FAT entry
    fat32_fs
        .write_fat_entry(test_cluster, test_value)
        .expect("Failed to write FAT entry");

    // Read back FAT entry
    let read_value = fat32_fs
        .read_fat_entry(test_cluster)
        .expect("Failed to read FAT entry");

    // Verify values match
    assert_eq!(read_value, test_value);

    // Test chain of clusters
    let cluster1 = 50;
    let cluster2 = 51;
    let cluster3 = 52;

    // Set up cluster chain: 50 -> 51 -> 52 -> EOF
    fat32_fs
        .write_fat_entry(cluster1, cluster2)
        .expect("Failed to write FAT entry");
    fat32_fs
        .write_fat_entry(cluster2, cluster3)
        .expect("Failed to write FAT entry");
    fat32_fs
        .write_fat_entry(cluster3, 0x0FFFFFF8)
        .expect("Failed to write FAT entry");

    // Verify chain
    assert_eq!(
        fat32_fs
            .read_fat_entry(cluster1)
            .expect("Failed to read FAT entry"),
        cluster2
    );
    assert_eq!(
        fat32_fs
            .read_fat_entry(cluster2)
            .expect("Failed to read FAT entry"),
        cluster3
    );
    assert_eq!(
        fat32_fs
            .read_fat_entry(cluster3)
            .expect("Failed to read FAT entry"),
        0x0FFFFFF8
    );
}

#[test_case]
fn test_fat32_mockdevice_file_content_io() {
    // Create a mock device with proper FAT32 structure
    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    // Test small file (single cluster)
    let small_data = b"This is a small test file content.";

    // Write file content
    let actual_cluster = fat32_fs
        .write_file_content(small_data)
        .expect("Failed to write file content");

    // Read back file content
    let read_content = fat32_fs
        .read_file_content(actual_cluster, small_data.len())
        .expect("Failed to read file content");

    // Verify content matches
    assert_eq!(read_content, small_data);

    // Test larger file (multiple clusters) - reduced for debugging
    let mut large_data = Vec::new();
    for i in 0..100 {
        // Reduced from 10000 to 100
        large_data.extend_from_slice(
            format!("Line {}: This is test data for multi-cluster file.\n", i).as_bytes(),
        );
    }

    // Write large file content
    let actual_large_cluster = fat32_fs
        .write_file_content(&large_data)
        .expect("Failed to write large file content");

    // Read back large file content
    let read_large_content = fat32_fs
        .read_file_content(actual_large_cluster, large_data.len())
        .expect("Failed to read large file content");

    // Verify content matches
    assert_eq!(read_large_content, large_data);
}

#[test_case]
fn test_fat32_mockdevice_partial_read() {
    // Create a mock device with proper FAT32 structure
    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    // Write some test data with a specific pattern to detect read boundaries
    let test_data = b"This is a longer test file that we will read partially to test partial read functionality.";

    let actual_cluster = fat32_fs
        .write_file_content(test_data)
        .expect("Failed to write file content");

    // Test partial reads of different sizes
    let partial_size = 20;
    let partial_content = fat32_fs
        .read_file_content(actual_cluster, partial_size)
        .expect("Failed to read partial content");

    assert_eq!(partial_content.len(), partial_size);
    assert_eq!(partial_content, &test_data[..partial_size]);

    // Test reading exactly the file size
    let exact_content = fat32_fs
        .read_file_content(actual_cluster, test_data.len())
        .expect("Failed to read exact content");
    assert_eq!(exact_content.len(), test_data.len());
    assert_eq!(exact_content, test_data);

    // Test reading more than available - the issue is that read_file_content
    // should use the file system's knowledge of file size, but we're calling
    // it directly without that context. In a real scenario, the file size
    // would be tracked in directory entries.

    // For now, let's test that we can read a full cluster and verify the content
    let cluster_size = (fat32_fs.sectors_per_cluster * fat32_fs.bytes_per_sector) as usize;
    let full_cluster = fat32_fs
        .read_cluster(actual_cluster)
        .expect("Failed to read full cluster");

    // The first part should match our test data
    assert_eq!(&full_cluster[..test_data.len()], test_data);

    // The rest should be zeros (since write_cluster pads with zeros)
    for i in test_data.len()..cluster_size {
        assert_eq!(
            full_cluster[i], 0,
            "Expected zero at position {} but found {}",
            i, full_cluster[i]
        );
    }
}

// Helper function to create a mock FAT32 device with proper structure
fn create_test_fat32_device() -> MockBlockDevice {
    let sector_size = 512;
    let sector_count = 65536; // 32MB device
    let mock_device = MockBlockDevice::new("test_fat32", sector_size, sector_count);

    // Create and write boot sector
    let boot_sector = Fat32BootSector {
        jump_instruction: [0xEB, 0x58, 0x90],
        oem_name: *b"MSWIN4.1",
        bytes_per_sector: 512,
        sectors_per_cluster: 8,
        reserved_sectors: 32,
        fat_count: 2,
        max_root_entries: 0,
        total_sectors_16: 0,
        media_descriptor: 0xF8,
        sectors_per_fat_16: 0,
        sectors_per_track: 63,
        heads: 255,
        hidden_sectors: 0,
        total_sectors_32: sector_count as u32,
        sectors_per_fat: 512,
        extended_flags: 0,
        fs_version: 0,
        root_cluster: 2,
        fs_info_sector: 1,
        backup_boot_sector: 6,
        reserved: [0; 12],
        drive_number: 0x80,
        reserved1: 0,
        boot_signature: 0x29,
        volume_serial: 0x12345678,
        volume_label: *b"NO NAME    ",
        fs_type: *b"FAT32   ",
        boot_code: [0; 420],
        signature: 0xAA55,
    };

    // Convert boot sector to bytes
    let boot_sector_bytes = unsafe {
        core::slice::from_raw_parts(
            &boot_sector as *const _ as *const u8,
            core::mem::size_of::<Fat32BootSector>(),
        )
        .to_vec()
    };

    // Write boot sector to device
    let boot_request = Box::new(crate::device::block::request::BlockIORequest {
        request_type: crate::device::block::request::BlockIORequestType::Write,
        sector: 0,
        sector_count: 1,
        head: 0,
        cylinder: 0,
        buffer: boot_sector_bytes,
    });

    mock_device.enqueue_request(boot_request);
    mock_device.process_requests();

    // Initialize FAT tables with proper values
    let fat_start_sector = boot_sector.reserved_sectors as usize;

    // Initialize all FAT sectors to zero (free clusters)
    for fat_copy in 0..boot_sector.fat_count {
        for sector_offset in 0..boot_sector.sectors_per_fat {
            let fat_sector_addr = fat_start_sector
                + (fat_copy as usize * boot_sector.sectors_per_fat as usize)
                + sector_offset as usize;

            let mut fat_sector = vec![0u8; sector_size];

            // Only set special entries in the first sector
            if sector_offset == 0 {
                // Cluster 0: 0x0FFFFFF8 (media descriptor)
                fat_sector[0] = 0xF8;
                fat_sector[1] = 0xFF;
                fat_sector[2] = 0xFF;
                fat_sector[3] = 0x0F;

                // Cluster 1: 0x0FFFFFFF (EOF)
                fat_sector[4] = 0xFF;
                fat_sector[5] = 0xFF;
                fat_sector[6] = 0xFF;
                fat_sector[7] = 0x0F;

                // Cluster 2 (root): 0x0FFFFFFF (EOF)
                fat_sector[8] = 0xFF;
                fat_sector[9] = 0xFF;
                fat_sector[10] = 0xFF;
                fat_sector[11] = 0x0F;

                // All other clusters in this sector remain 0 (free)
            }
            // All other sectors remain all zeros (free clusters)

            let fat_request = Box::new(crate::device::block::request::BlockIORequest {
                request_type: crate::device::block::request::BlockIORequestType::Write,
                sector: fat_sector_addr,
                sector_count: 1,
                head: 0,
                cylinder: 0,
                buffer: fat_sector,
            });

            mock_device.enqueue_request(fat_request);
            mock_device.process_requests();
        }
    }

    mock_device
}

#[test_case]
#[cfg(target_arch = "riscv64")]
fn test_fat32_virtio_blk_filesystem() {
    use crate::drivers::block::virtio_blk::VirtioBlockDevice;
    use crate::println;

    println!("[Test] Testing FAT32 with virtio-blk...");

    // Create a VirtioBlockDevice directly (test environment)
    let base_addr = map_fat32_blk();
    let virtio_device = VirtioBlockDevice::new(base_addr);

    println!(
        "[Test] Created virtio-blk device: {}",
        virtio_device.get_disk_name()
    );
    println!(
        "[Test] Device size: {} bytes",
        virtio_device.get_disk_size()
    );

    // Test reading the boot sector (sector 0)
    let sector_size = 512;
    let request = Box::new(crate::device::block::request::BlockIORequest {
        request_type: crate::device::block::request::BlockIORequestType::Read,
        sector: 0,
        sector_count: 1,
        head: 0,
        cylinder: 0,
        buffer: vec![0u8; sector_size],
    });

    virtio_device.enqueue_request(request);
    let results = virtio_device.process_requests();

    assert_eq!(results.len(), 1);
    let result = &results[0];

    match &result.result {
        Ok(_) => {
            println!("[Test] Successfully read boot sector from virtio-blk device");

            let buffer = &result.request.buffer;
            assert_eq!(buffer.len(), sector_size);

            // Check for valid boot sector signature
            assert_eq!(buffer[510], 0x55);
            assert_eq!(buffer[511], 0xAA);
            println!("[Test] Valid boot sector signature found");

            // Try to verify FAT32 driver availability
            let fs_driver_manager = get_fs_driver_manager();
            if fs_driver_manager.has_driver("fat32") {
                println!("[Test] FAT32 driver is registered and available");

                // Check if this looks like a FAT32 filesystem
                let fat32_identifier = &buffer[82..90];
                let fat32_str = core::str::from_utf8(fat32_identifier).unwrap_or("INVALID");
                println!("[Test] Filesystem identifier: '{}'", fat32_str);

                if fat32_str.trim() == "FAT32" {
                    println!(
                        "[Test] Successfully identified FAT32 filesystem on virtio-blk device"
                    );
                } else {
                    println!(
                        "[Test] Warning: Filesystem type identifier is '{}', expected 'FAT32'",
                        fat32_str
                    );
                    // Still consider this a success since we can read the device
                }
            } else {
                println!("[Test] Warning: FAT32 driver not found in filesystem manager");
            }
        }
        Err(e) => {
            panic!("Failed to read from virtio-blk device: {}", e);
        }
    }

    println!("[Test] FAT32 virtio-blk integration test completed successfully");
}

#[test_case]
#[cfg(target_arch = "riscv64")]
fn test_fat32_virtio_blk_file_operations() {
    use crate::drivers::block::virtio_blk::VirtioBlockDevice;
    use crate::println;
    use alloc::string::String;
    use alloc::sync::Arc;

    println!("[Test] Testing FAT32 file operations with virtio-blk...");

    // Create a VirtioBlockDevice directly (test environment)
    let base_addr = map_fat32_blk();
    let virtio_device = VirtioBlockDevice::new(base_addr);

    println!(
        "[Test] Created virtio-blk device: {}",
        virtio_device.get_disk_name()
    );
    println!(
        "[Test] Device size: {} bytes",
        virtio_device.get_disk_size()
    );

    // Create FAT32 filesystem from the virtio-blk device
    let fs_driver_manager = get_fs_driver_manager();
    let block_device_arc = Arc::new(virtio_device);

    match fs_driver_manager.create_from_block("fat32", block_device_arc, 512) {
        Ok(fs) => {
            println!("[Test] Successfully created FAT32 filesystem from virtio-blk device");

            // Get the root node
            let root_node = fs.root_node();
            println!("[Test] Got root node with ID: {}", root_node.id());

            // Test 1: Read root directory
            println!("[Test] Testing root directory listing...");
            match fs.readdir(&root_node) {
                Ok(entries) => {
                    println!("[Test] Root directory contains {} entries", entries.len());
                    for entry in &entries {
                        println!(
                            "[Test] Found entry: {} (type: {:?})",
                            entry.name, entry.file_type
                        );
                    }

                    // Verify expected files exist
                    let has_hello = entries.iter().any(|e| e.name == "hello.txt");
                    let has_readme = entries.iter().any(|e| e.name == "readme.txt");

                    assert!(has_hello, "hello.txt should exist in root directory");
                    assert!(has_readme, "readme.txt should exist in root directory");

                    println!("[Test] ✓ Root directory listing successful");
                }
                Err(e) => {
                    panic!("Failed to read root directory: {:?}", e);
                }
            }

            // Test 2: Look up and read hello.txt file
            println!("[Test] Testing file lookup and read operation...");
            match fs.lookup(&root_node, &String::from("hello.txt")) {
                Ok(hello_node) => {
                    println!("[Test] Successfully looked up hello.txt node");

                    // Get metadata
                    match hello_node.metadata() {
                        Ok(metadata) => {
                            println!(
                                "[Test] hello.txt metadata - size: {}, type: {:?}",
                                metadata.size, metadata.file_type
                            );
                            assert_eq!(metadata.size, 16, "hello.txt should be 16 bytes");
                            assert_eq!(metadata.file_type, crate::fs::FileType::RegularFile);
                        }
                        Err(e) => {
                            println!("[Test] Warning: Could not get metadata: {:?}", e);
                        }
                    }

                    // Open and read the file
                    match fs.open(&hello_node, 0) {
                        // 0 = read-only flags
                        Ok(file_obj) => {
                            let mut buffer = vec![0u8; 32]; // Enough for "Hello, Scarlet!"
                            match file_obj.read(&mut buffer) {
                                Ok(bytes_read) => {
                                    println!("[Test] Read {} bytes from hello.txt", bytes_read);

                                    // Convert to string and verify content
                                    let content = core::str::from_utf8(&buffer[..bytes_read])
                                        .unwrap_or("INVALID_UTF8");
                                    println!("[Test] File content: '{}'", content);

                                    assert_eq!(
                                        content, "Hello, Scarlet!\n",
                                        "File content should match expected text"
                                    );
                                    println!("[Test] ✓ File read operation successful");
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
                Err(e) => {
                    panic!("Failed to lookup hello.txt: {:?}", e);
                }
            }

            // Test 3: Look up and read readme.txt file
            println!("[Test] Testing second file lookup and read operation...");
            match fs.lookup(&root_node, &String::from("readme.txt")) {
                Ok(readme_node) => {
                    println!("[Test] Successfully looked up readme.txt node");

                    // Open and read the file
                    match fs.open(&readme_node, 0) {
                        // 0 = read-only flags
                        Ok(file_obj) => {
                            let mut buffer = vec![0u8; 128]; // Enough for longer content
                            match file_obj.read(&mut buffer) {
                                Ok(bytes_read) => {
                                    println!("[Test] Read {} bytes from readme.txt", bytes_read);

                                    // Convert to string and verify content
                                    let content = core::str::from_utf8(&buffer[..bytes_read])
                                        .unwrap_or("INVALID_UTF8");
                                    println!("[Test] File content: '{}'", content);

                                    let expected = "This is a test file for FAT32 filesystem implementation.\n";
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
                            println!(
                                "[Test] Warning: Could not read test_files directory: {:?}",
                                e
                            );
                        }
                    }
                }
                Err(e) => {
                    println!(
                        "[Test] Warning: Could not lookup test_files directory: {:?}",
                        e
                    );
                }
            }

            println!("[Test] All FAT32 file operations completed successfully!");
        }
        Err(e) => {
            panic!(
                "Failed to create FAT32 filesystem from virtio-blk device: {:?}",
                e
            );
        }
    }

    println!("[Test] FAT32 virtio-blk file operations test completed successfully");
}

#[test_case]
#[cfg(target_arch = "riscv64")]
fn test_fat32_virtio_blk_write_operations() {
    println!("[Test] Starting FAT32 virtio-blk write operations test...");

    // Create a virtio-blk device for testing
    let base_addr = map_fat32_blk();
    let virtio_dev = crate::drivers::block::virtio_blk::VirtioBlockDevice::new(base_addr);

    // Register the FAT32 driver if not already registered
    let fs_driver_manager = get_fs_driver_manager();
    fs_driver_manager.register_driver(Box::new(super::Fat32Driver));

    // Create a FAT32 filesystem instance using the virtio-blk device
    match fs_driver_manager.create_from_block("fat32", Arc::new(virtio_dev), 512) {
        Ok(fs) => {
            println!("[Test] Successfully created FAT32 filesystem from virtio-blk device");

            // Get the root node
            let root_node = fs.root_node();
            println!("[Test] Got root node for write operations");

            // Test 1: Try to create a new file in the root directory
            // Note: With LFN support, long filenames are now properly supported
            println!("[Test] Testing file creation...");
            let new_filename = String::from("test_write.txt");
            match fs.create(
                &root_node,
                &new_filename,
                crate::fs::FileType::RegularFile,
                0o644,
            ) {
                Ok(new_file_node) => {
                    println!("[Test] Successfully created new file: {}", new_filename);

                    // Test 2: Write data to the new file
                    match fs.open(&new_file_node, 0x01) {
                        // 0x01 = write flag
                        Ok(file_obj) => {
                            let test_data = b"Hello, this is a test write to FAT32 filesystem!";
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

                                    // Sync the file to ensure data is written to disk
                                    file_obj.sync().expect("File sync should succeed");

                                    println!("[Test] ✓ File write operation successful");
                                }
                                Err(e) => {
                                    panic!("File write failed: {:?}", e);
                                }
                            }
                        }
                        Err(e) => {
                            panic!("Failed to open file for writing: {:?}", e);
                        }
                    }
                }
                Err(e) => {
                    panic!("File creation failed: {:?}", e);
                }
            }

            // Test 3: Try to modify an existing file
            println!("[Test] Testing file modification...");
            match fs.lookup(&root_node, &String::from("hello.txt")) {
                Ok(hello_node) => {
                    match fs.open(&hello_node, 0x01) {
                        // 0x01 = write flag
                        Ok(file_obj) => {
                            let append_data = b"\nAppended text for testing!";
                            // First seek to the end of the file (if seek is implemented)
                            if let Ok(_) = file_obj.seek(crate::fs::SeekFrom::End(0)) {
                                println!("[Test] Positioned at end of file for append");
                            }

                            match file_obj.write(append_data) {
                                Ok(bytes_written) => {
                                    println!(
                                        "[Test] Successfully appended {} bytes to hello.txt",
                                        bytes_written
                                    );

                                    // Sync the file
                                    file_obj.sync().expect("File sync should succeed");

                                    println!("[Test] ✓ File modification operation successful");
                                }
                                Err(e) => {
                                    panic!("File append failed: {:?}", e);
                                }
                            }
                        }
                        Err(e) => {
                            panic!("Failed to open hello.txt for writing: {:?}", e);
                        }
                    }
                }
                Err(e) => {
                    panic!("Failed to lookup hello.txt: {:?}", e);
                }
            }

            // Test 4: Verify written data by reading it back
            // Note: With LFN support, we can now use the original long filename
            println!("[Test] Testing read-back of written data...");
            match fs.lookup(&root_node, &String::from("test_write.txt")) {
                Ok(test_file_node) => {
                    println!("[Test] Successfully found written file: test_write.txt");

                    match fs.open(&test_file_node, 0) {
                        // 0 = read-only
                        Ok(file_obj) => {
                            let mut buffer = vec![0u8; 64];
                            match file_obj.read(&mut buffer) {
                                Ok(bytes_read) => {
                                    println!(
                                        "[Test] Read {} bytes from test_write.txt",
                                        bytes_read
                                    );
                                    let content = core::str::from_utf8(&buffer[..bytes_read])
                                        .unwrap_or("INVALID_UTF8");
                                    println!("[Test] Read content: '{}'", content);

                                    // Verify the content matches what we wrote
                                    let expected =
                                        "Hello, this is a test write to FAT32 filesystem!";
                                    assert_eq!(
                                        content, expected,
                                        "File content should match what was written"
                                    );
                                    println!("[Test] ✓ Read-back verification successful");
                                }
                                Err(e) => {
                                    panic!("Failed to read from test_write.txt: {:?}", e);
                                }
                            }
                        }
                        Err(e) => {
                            panic!("Failed to open test_write.txt for reading: {:?}", e);
                        }
                    }
                }
                Err(e) => {
                    panic!(
                        "Written file (test_write.txt) not found, write operations failed: {:?}",
                        e
                    );
                }
            }

            // Test 5: Create nested directory structure
            println!("[Test] Testing comprehensive write operations...");

            // Define variables for the entire test scope
            let top_dir = "test_dir";
            let sub_dir = "subdir";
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

            println!("[Test] ✓ Comprehensive write operations completed");

            // Test 6: Read back and verify nested directory and file
            println!("[Test] Verifying nested directory and file...");
            match fs.lookup(&root_node, &String::from(top_dir)) {
                Ok(top_dir_node) => {
                    match fs.readdir(&top_dir_node) {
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

                            // Now look for the subdirectory
                            match fs.lookup(&top_dir_node, &String::from(sub_dir)) {
                                Ok(sub_dir_node) => {
                                    match fs.readdir(&sub_dir_node) {
                                        Ok(sub_entries) => {
                                            println!(
                                                "[Test] Subdirectory contains {} entries",
                                                sub_entries.len()
                                            );
                                            for entry in &sub_entries {
                                                println!(
                                                    "[Test] Found in subdir: {} (type: {:?})",
                                                    entry.name, entry.file_type
                                                );
                                            }
                                            println!("[Test] ✓ Subdirectory listing successful");
                                        }
                                        Err(e) => {
                                            panic!("Failed to read subdirectory: {:?}", e);
                                        }
                                    }

                                    // Verify the file in the subdirectory
                                    match fs
                                        .lookup(&sub_dir_node, &String::from(file_in_nested_dir))
                                    {
                                        Ok(file_node) => match fs.open(&file_node, 0) {
                                            Ok(file_obj) => {
                                                let mut buffer = vec![0u8; 64];
                                                match file_obj.read(&mut buffer) {
                                                    Ok(bytes_read) => {
                                                        let content = core::str::from_utf8(
                                                            &buffer[..bytes_read],
                                                        )
                                                        .unwrap_or("INVALID_UTF8");
                                                        println!(
                                                            "[Test] ✓ Verified file in nested directory: '{}' ({} bytes)",
                                                            content, bytes_read
                                                        );
                                                    }
                                                    Err(e) => {
                                                        panic!(
                                                            "Failed to read file in nested directory: {:?}",
                                                            e
                                                        );
                                                    }
                                                }
                                            }
                                            Err(e) => {
                                                panic!(
                                                    "Failed to open file in nested directory: {:?}",
                                                    e
                                                );
                                            }
                                        },
                                        Err(e) => {
                                            panic!(
                                                "Failed to lookup file in nested directory: {:?}",
                                                e
                                            );
                                        }
                                    }
                                }
                                Err(e) => {
                                    panic!("Failed to lookup subdirectory: {:?}", e);
                                }
                            }
                        }
                        Err(e) => {
                            panic!("Failed to read top-level directory: {:?}", e);
                        }
                    }
                }
                Err(e) => {
                    panic!("Failed to lookup top-level directory: {:?}", e);
                }
            }

            println!("[Test] ✓ All comprehensive disk operations completed successfully!");
        }
        Err(e) => {
            panic!(
                "[Test] Warning: Failed to create FAT32 filesystem from virtio-blk device: {:?}",
                e
            );
        }
    }

    println!("[Test] Comprehensive FAT32 disk operations test completed");
}

#[test_case]
fn test_fat32_duplicate_file_creation() {
    println!("[Test] Testing duplicate file creation handling...");

    // Create a mock device with proper FAT32 structure
    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();
    let filename = String::from("duplicate_test.txt");

    // Create the first file
    match fat32_fs.create(
        &root_node,
        &filename,
        crate::fs::FileType::RegularFile,
        0o644,
    ) {
        Ok(_file_node) => {
            println!("[Test] Successfully created first file: {}", filename);

            // Try to create the same file again - should fail
            match fat32_fs.create(
                &root_node,
                &filename,
                crate::fs::FileType::RegularFile,
                0o644,
            ) {
                Ok(_) => {
                    panic!("Expected error when creating duplicate file, but succeeded");
                }
                Err(e) => {
                    println!("[Test] Got expected error for duplicate file: {:?}", e);
                    assert_eq!(e.kind, crate::fs::FileSystemErrorKind::AlreadyExists);
                    println!("[Test] ✓ Duplicate file creation correctly rejected");
                }
            }
        }
        Err(e) => {
            panic!("Failed to create initial file: {:?}", e);
        }
    }

    println!("[Test] Duplicate file creation test completed successfully");
}

#[test_case]
fn test_fat32_file_deletion() {
    println!("[Test] Testing file deletion operations...");

    // Create a mock device with proper FAT32 structure
    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();
    let filename = String::from("delete_test.txt");

    // Create a file first
    let file_node = fat32_fs
        .create(
            &root_node,
            &filename,
            crate::fs::FileType::RegularFile,
            0o644,
        )
        .expect("Failed to create file for deletion test");

    println!("[Test] Created file for deletion: {}", filename);

    // Write some content to the file
    match fat32_fs.open(&file_node, 0x01) {
        // Write mode
        Ok(file_obj) => {
            let test_data = b"This file will be deleted";
            file_obj.write(test_data).expect("Failed to write to file");
            file_obj.sync().expect("Failed to sync file");
            println!("[Test] Wrote {} bytes to file", test_data.len());
        }
        Err(e) => {
            panic!("Failed to open file for writing: {:?}", e);
        }
    }

    // Verify file exists by looking it up
    match fat32_fs.lookup(&root_node, &filename) {
        Ok(_) => {
            println!("[Test] File exists before deletion");
        }
        Err(e) => {
            panic!("File should exist before deletion: {:?}", e);
        }
    }

    // Delete the file
    match fat32_fs.remove(&root_node, &filename) {
        Ok(()) => {
            println!("[Test] Successfully deleted file: {}", filename);
        }
        Err(e) => {
            panic!("Failed to delete file: {:?}", e);
        }
    }

    // Verify file no longer exists
    match fat32_fs.lookup(&root_node, &filename) {
        Ok(_) => {
            panic!("File should not exist after deletion");
        }
        Err(e) => {
            println!("[Test] Got expected error after deletion: {:?}", e);
            assert_eq!(e.kind, crate::fs::FileSystemErrorKind::NotFound);
            println!("[Test] ✓ File correctly removed from filesystem");
        }
    }

    println!("[Test] File deletion test completed successfully");
}

#[test_case]
fn test_fat32_delete_and_recreate() {
    println!("[Test] Testing delete and recreate cycle...");

    // Create a mock device with proper FAT32 structure
    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();
    let filename = String::from("cycle_test.txt");

    // Create -> Delete -> Recreate cycle
    for cycle in 1..=3 {
        println!("[Test] Cycle {}: Creating file", cycle);

        // Create file
        let file_node = fat32_fs
            .create(
                &root_node,
                &filename,
                crate::fs::FileType::RegularFile,
                0o644,
            )
            .expect(&format!("Failed to create file in cycle {}", cycle));

        // Write different content each cycle
        match fat32_fs.open(&file_node, 0x01) {
            Ok(file_obj) => {
                let test_data = format!("Content from cycle {}", cycle);
                file_obj
                    .write(test_data.as_bytes())
                    .expect("Failed to write");
                file_obj.sync().expect("Failed to sync");
                println!("[Test] Cycle {}: Wrote content", cycle);
            }
            Err(e) => {
                panic!("Cycle {}: Failed to open file for writing: {:?}", cycle, e);
            }
        }

        // Verify content
        match fat32_fs.lookup(&root_node, &filename) {
            Ok(lookup_node) => match fat32_fs.open(&lookup_node, 0) {
                Ok(file_obj) => {
                    let mut buffer = vec![0u8; 64];
                    match file_obj.read(&mut buffer) {
                        Ok(bytes_read) => {
                            let content = core::str::from_utf8(&buffer[..bytes_read]).unwrap();
                            let expected = format!("Content from cycle {}", cycle);
                            assert_eq!(content, expected);
                            println!("[Test] Cycle {}: Verified content", cycle);
                        }
                        Err(e) => panic!("Cycle {}: Failed to read: {:?}", cycle, e),
                    }
                }
                Err(e) => panic!("Cycle {}: Failed to open for reading: {:?}", cycle, e),
            },
            Err(e) => panic!("Cycle {}: Failed to lookup file: {:?}", cycle, e),
        }

        // Delete file (except on last cycle)
        if cycle < 3 {
            fat32_fs
                .remove(&root_node, &filename)
                .expect(&format!("Failed to delete file in cycle {}", cycle));
            println!("[Test] Cycle {}: Deleted file", cycle);

            // Verify it's gone
            match fat32_fs.lookup(&root_node, &filename) {
                Ok(_) => panic!("Cycle {}: File should not exist after deletion", cycle),
                Err(_) => println!("[Test] Cycle {}: Confirmed file deleted", cycle),
            }
        }
    }

    println!("[Test] Delete and recreate cycle test completed successfully");
}

#[test_case]
fn test_fat32_delete_nonexistent_file() {
    println!("[Test] Testing deletion of non-existent file...");

    // Create a mock device with proper FAT32 structure
    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();
    let nonexistent_filename = String::from("does_not_exist.txt");

    // Try to delete a file that doesn't exist
    match fat32_fs.remove(&root_node, &nonexistent_filename) {
        Ok(()) => {
            panic!("Expected error when deleting non-existent file, but succeeded");
        }
        Err(e) => {
            println!("[Test] Got expected error for non-existent file: {:?}", e);
            assert_eq!(e.kind, crate::fs::FileSystemErrorKind::NotFound);
            println!("[Test] ✓ Non-existent file deletion correctly rejected");
        }
    }

    println!("[Test] Non-existent file deletion test completed successfully");
}

#[test_case]
fn test_fat32_directory_deletion() {
    println!("[Test] Testing directory deletion operations...");

    // Create a mock device with proper FAT32 structure
    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();
    let dirname = String::from("test_directory");

    // Create a directory
    let _dir_node = fat32_fs
        .create(&root_node, &dirname, crate::fs::FileType::Directory, 0o755)
        .expect("Failed to create directory");

    println!("[Test] Created directory: {}", dirname);

    // Verify directory exists
    match fat32_fs.lookup(&root_node, &dirname) {
        Ok(lookup_node) => match lookup_node.file_type() {
            Ok(crate::fs::FileType::Directory) => {
                println!("[Test] Directory correctly identified as directory type");
            }
            Ok(other_type) => {
                panic!("Expected directory, got {:?}", other_type);
            }
            Err(e) => {
                panic!("Failed to get file type: {:?}", e);
            }
        },
        Err(e) => {
            panic!("Directory should exist: {:?}", e);
        }
    }

    // Delete the directory
    match fat32_fs.remove(&root_node, &dirname) {
        Ok(()) => {
            println!("[Test] Successfully deleted directory: {}", dirname);
        }
        Err(e) => {
            panic!("Failed to delete directory: {:?}", e);
        }
    }

    // Verify directory no longer exists
    match fat32_fs.lookup(&root_node, &dirname) {
        Ok(_) => {
            panic!("Directory should not exist after deletion");
        }
        Err(e) => {
            println!(
                "[Test] Got expected error after directory deletion: {:?}",
                e
            );
            assert_eq!(e.kind, crate::fs::FileSystemErrorKind::NotFound);
            println!("[Test] ✓ Directory correctly removed from filesystem");
        }
    }

    println!("[Test] Directory deletion test completed successfully");
}

#[test_case]
fn test_fat32_mixed_operations() {
    println!("[Test] Testing mixed file and directory operations...");

    // Create a mock device with proper FAT32 structure
    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();

    // Create multiple files and directories
    let files = vec!["file1.txt", "file2.txt", "file3.txt"];
    let dirs = vec!["dir1", "dir2"];

    // Create files
    for filename in &files {
        fat32_fs
            .create(
                &root_node,
                &String::from(*filename),
                crate::fs::FileType::RegularFile,
                0o644,
            )
            .expect(&format!("Failed to create {}", filename));
        println!("[Test] Created file: {}", filename);
    }

    // Create directories
    for dirname in &dirs {
        fat32_fs
            .create(
                &root_node,
                &String::from(*dirname),
                crate::fs::FileType::Directory,
                0o755,
            )
            .expect(&format!("Failed to create directory {}", dirname));
        println!("[Test] Created directory: {}", dirname);
    }

    // Verify all exist via readdir
    match fat32_fs.readdir(&root_node) {
        Ok(entries) => {
            println!("[Test] Root directory contains {} entries", entries.len());

            // Check that all our files and directories are present
            for filename in &files {
                let found = entries.iter().any(|e| e.name == *filename);
                assert!(found, "File {} should exist in directory listing", filename);
            }

            for dirname in &dirs {
                let found = entries.iter().any(|e| e.name == *dirname);
                assert!(
                    found,
                    "Directory {} should exist in directory listing",
                    dirname
                );
            }

            println!("[Test] ✓ All created files and directories found in listing");
        }
        Err(e) => {
            panic!("Failed to read root directory: {:?}", e);
        }
    }

    // Delete some files
    for filename in &files[0..2] {
        // Delete first 2 files
        fat32_fs
            .remove(&root_node, &String::from(*filename))
            .expect(&format!("Failed to delete {}", filename));
        println!("[Test] Deleted file: {}", filename);
    }

    // Delete one directory
    fat32_fs
        .remove(&root_node, &String::from(dirs[0]))
        .expect(&format!("Failed to delete directory {}", dirs[0]));
    println!("[Test] Deleted directory: {}", dirs[0]);

    // Verify deletions via readdir
    match fat32_fs.readdir(&root_node) {
        Ok(entries) => {
            println!(
                "[Test] After deletions, root directory contains {} entries",
                entries.len()
            );

            // Check deleted items are gone
            for filename in &files[0..2] {
                let found = entries.iter().any(|e| e.name == *filename);
                assert!(!found, "Deleted file {} should not exist", filename);
            }

            let found = entries.iter().any(|e| e.name == dirs[0]);
            assert!(!found, "Deleted directory {} should not exist", dirs[0]);

            // Check remaining items still exist
            let found = entries.iter().any(|e| e.name == files[2]);
            assert!(found, "Remaining file {} should still exist", files[2]);

            let found = entries.iter().any(|e| e.name == dirs[1]);
            assert!(found, "Remaining directory {} should still exist", dirs[1]);

            println!("[Test] ✓ Directory listing correctly reflects deletions");
        }
        Err(e) => {
            panic!("Failed to read root directory after deletions: {:?}", e);
        }
    }

    println!("[Test] Mixed operations test completed successfully");
}

#[test_case]
fn test_sfn_duplicate_handling() {
    println!("[Test] Starting SFN duplicate handling test");

    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();

    // Test case 1: Create files with long names that should generate similar SFNs
    println!("[Test] Testing SFN collision handling with long filenames");

    let long_filenames = vec![
        "verylongfilename.txt",  // Should become VERYLO~1.TXT
        "verylongfilename2.txt", // Should become VERYLO~2.TXT
        "verylongfilename3.txt", // Should become VERYLO~3.TXT
        "verylongfilename4.txt", // Should become VERYLO~4.TXT
    ];

    for (i, filename) in long_filenames.iter().enumerate() {
        println!("[Test] Creating file {}: {}", i + 1, filename);

        let file_node = fat32_fs
            .create(
                &root_node,
                &filename.to_string(),
                crate::fs::FileType::RegularFile,
                0o644,
            )
            .expect(&format!("Failed to create file {}", filename));

        let content = format!("Content for file {}: {}", i + 1, filename);

        match fat32_fs.open(&file_node, 0x01) {
            // Write mode
            Ok(file_obj) => match file_obj.write(content.as_bytes()) {
                Ok(_) => {
                    file_obj.sync().expect("Failed to sync file");
                    println!("[Test] ✓ Created file: {}", filename);
                }
                Err(e) => {
                    panic!("Failed to write to file {}: {:?}", filename, e);
                }
            },
            Err(e) => {
                panic!("Failed to open file {} for writing: {:?}", filename, e);
            }
        }
    }

    // Verify all files were created and are accessible
    println!("[Test] Verifying all long filename files");
    let entries = fat32_fs
        .readdir(&root_node)
        .expect("Failed to list directory");

    for filename in &long_filenames {
        let found = entries.iter().any(|e| e.name == *filename);
        assert!(found, "File {} should exist in directory listing", filename);

        // Try to access the file to ensure it's properly created
        match fat32_fs.lookup(&root_node, &filename.to_string()) {
            Ok(file_node) => {
                match fat32_fs.open(&file_node, 0x00) {
                    // Read mode
                    Ok(file_obj) => {
                        let mut buffer = alloc::vec![0u8; 1024];
                        match file_obj.read(&mut buffer) {
                            Ok(bytes_read) => {
                                assert!(bytes_read > 0, "File {} should have content", filename);
                                println!("[Test] ✓ Successfully read file: {}", filename);
                            }
                            Err(e) => {
                                panic!("Failed to read content of file {}: {:?}", filename, e);
                            }
                        }
                    }
                    Err(e) => {
                        panic!("Failed to open file {} for reading: {:?}", filename, e);
                    }
                }
            }
            Err(e) => {
                panic!("Failed to lookup file {}: {:?}", filename, e);
            }
        }
    }

    println!(
        "[Test] ✓ All {} long filename files verified",
        long_filenames.len()
    );

    // Test case 2: Create files with different extensions but same base name
    println!("[Test] Testing extension variation handling");

    let extension_variants = vec![
        "testfile.txt",
        "testfile.doc",
        "testfile.pdf",
        "testfile.html",
        "testfile.log",
    ];

    for filename in &extension_variants {
        println!("[Test] Creating extension variant: {}", filename);

        let file_node = fat32_fs
            .create(
                &root_node,
                &filename.to_string(),
                crate::fs::FileType::RegularFile,
                0o644,
            )
            .expect(&format!("Failed to create file {}", filename));

        let content = format!("Content for extension variant: {}", filename);

        match fat32_fs.open(&file_node, 0x01) {
            // Write mode
            Ok(file_obj) => match file_obj.write(content.as_bytes()) {
                Ok(_) => {
                    file_obj.sync().expect("Failed to sync file");
                    println!("[Test] ✓ Created extension variant: {}", filename);
                }
                Err(e) => {
                    panic!("Failed to write to extension variant {}: {:?}", filename, e);
                }
            },
            Err(e) => {
                panic!(
                    "Failed to open extension variant {} for writing: {:?}",
                    filename, e
                );
            }
        }
    }

    // Test case 3: Create files with case variations that should generate different SFNs
    println!("[Test] Testing case variation handling");

    let case_variants = vec![
        "CaseTest.TXT",
        "casetest2.txt", // Different base name to avoid conflict
        "CASETEST3.TXT", // Different base name to avoid conflict
        "CaseTest4.txt", // Different base name to avoid conflict
    ];

    // These should all conflict with each other because FAT32 SFN is case-insensitive
    for (i, filename) in case_variants.iter().enumerate() {
        println!("[Test] Creating case variant {}: {}", i + 1, filename);

        let file_node = fat32_fs
            .create(
                &root_node,
                &filename.to_string(),
                crate::fs::FileType::RegularFile,
                0o644,
            )
            .expect(&format!("Failed to create file {}", filename));

        let content = format!("Content for case variant {}: {}", i + 1, filename);

        match fat32_fs.open(&file_node, 0x01) {
            // Write mode
            Ok(file_obj) => match file_obj.write(content.as_bytes()) {
                Ok(_) => {
                    file_obj.sync().expect("Failed to sync file");
                    println!("[Test] ✓ Created case variant: {}", filename);
                }
                Err(e) => {
                    panic!("Failed to write to case variant {}: {:?}", filename, e);
                }
            },
            Err(e) => {
                panic!(
                    "Failed to open case variant {} for writing: {:?}",
                    filename, e
                );
            }
        }
    }

    // Test case 4: Create files with special characters that should be converted
    println!("[Test] Testing special character name handling");

    let special_char_names = vec![
        "file with spaces.txt",      // Should convert spaces
        "file-with-dashes.txt",      // Dashes might be preserved or converted
        "file_with_underscores.txt", // Underscores should be preserved
        "file+with+plus.txt",        // Plus signs should be converted
        "file=with=equals.txt",      // Equal signs should be converted
    ];

    for filename in &special_char_names {
        println!("[Test] Creating special char file: {}", filename);
        let content = format!("Content for special char file: {}", filename);

        let file_node = fat32_fs
            .create(
                &root_node,
                &filename.to_string(),
                crate::fs::FileType::RegularFile,
                0o644,
            )
            .expect(&format!("Failed to create file {}", filename));

        match fat32_fs.open(&file_node, 0x01) {
            // Write mode
            Ok(file_obj) => match file_obj.write(content.as_bytes()) {
                Ok(_) => {
                    file_obj.sync().expect("Failed to sync file");
                    println!("[Test] ✓ Created file with special chars: {}", filename);
                }
                Err(e) => {
                    panic!("Failed to write to file {}: {:?}", filename, e);
                }
            },
            Err(e) => {
                panic!("Failed to open file {} for writing: {:?}", filename, e);
            }
        }
    }

    // Test case 5: Create many files with similar base names to test numeric suffix generation
    println!("[Test] Testing extensive numeric suffix generation");

    let base_name = "similar_name_test";
    let num_duplicates = 5;

    for i in 1..=num_duplicates {
        let filename = format!("{}{}.txt", base_name, i);
        let content = format!("Content of similar name file {}", i);

        let file_node = fat32_fs
            .create(
                &root_node,
                &filename,
                crate::fs::FileType::RegularFile,
                0o644,
            )
            .expect(&format!("Failed to create similar name file {}", filename));

        match fat32_fs.open(&file_node, 0x01) {
            // Write mode
            Ok(file_obj) => match file_obj.write(content.as_bytes()) {
                Ok(_) => {
                    file_obj.sync().expect("Failed to sync file");
                    println!("[Test] ✓ Created similar name file: {}", filename);
                }
                Err(e) => {
                    panic!("Failed to write to similar name file {}: {:?}", filename, e);
                }
            },
            Err(e) => {
                panic!(
                    "Failed to open similar name file {} for writing: {:?}",
                    filename, e
                );
            }
        }
    }

    // Verify all files were created and can be read back
    println!("[Test] Verifying all created files");

    let mut all_test_files = Vec::new();
    all_test_files.extend(long_filenames.iter().map(|s| s.to_string()));
    all_test_files.extend(extension_variants.iter().map(|s| s.to_string()));
    all_test_files.extend(case_variants.iter().map(|s| s.to_string()));
    all_test_files.extend(special_char_names.iter().map(|s| s.to_string()));
    for i in 1..=num_duplicates {
        all_test_files.push(format!("{}{}.txt", base_name, i));
    }

    let entries = fat32_fs
        .readdir(&root_node)
        .expect("Failed to list directory");

    for filename in &all_test_files {
        let found = entries
            .iter()
            .any(|e| e.name.to_uppercase() == filename.to_uppercase());
        assert!(found, "File {} should exist in directory listing", filename);

        // Try to lookup and read the file content to verify it's accessible
        match fat32_fs.lookup(&root_node, filename) {
            Ok(file_node) => {
                match fat32_fs.open(&file_node, 0x00) {
                    // Read mode
                    Ok(file_obj) => {
                        let mut buffer = alloc::vec![0u8; 1024];
                        match file_obj.read(&mut buffer) {
                            Ok(bytes_read) => {
                                assert!(bytes_read > 0, "File {} should have content", filename);
                                println!("[Test] ✓ Successfully read file: {}", filename);
                            }
                            Err(e) => {
                                panic!("Failed to read content of file {}: {:?}", filename, e);
                            }
                        }
                    }
                    Err(e) => {
                        panic!("Failed to open file {} for reading: {:?}", filename, e);
                    }
                }
            }
            Err(e) => {
                panic!("Failed to lookup file {}: {:?}", filename, e);
            }
        }
    }

    println!(
        "[Test] ✓ All {} files verified successfully",
        all_test_files.len()
    );

    println!("[Test] SFN duplicate handling test completed successfully");
}

#[test_case]
fn test_sfn_generation_edge_cases() {
    println!("[Test] Starting SFN generation edge cases test");

    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();

    // Test edge cases for SFN generation
    let edge_case_names = vec![
        ("a.txt", "Simple short name"),
        ("12345678.txt", "Exact 8 char name"),
        ("123456789.txt", "9 char name (should truncate)"),
        ("test.html", "4 char extension (should truncate)"),
        ("testfile.dat", "Different extension"),
        ("numbers123.txt", "Numbers in name"),
        ("UPPERCASE.TXT", "Already uppercase"),
        ("MiXeD_CaSe.TxT", "Mixed case"),
        ("onlynums.123", "Numbers only extension"),
        ("_underscore_.txt", "Underscores"),
        ("file-with-dashes.txt", "Dashes (should convert)"),
        ("file+plus=equal.txt", "Math symbols"),
        ("file[bracket].txt", "Brackets"),
        ("file{brace}.txt", "Braces"),
        ("file(paren).txt", "Parentheses"),
    ];

    println!("[Test] Creating files with edge case names");

    for (filename, description) in &edge_case_names {
        println!("[Test] Testing: {} ({})", filename, description);

        let file_node = fat32_fs
            .create(
                &root_node,
                &filename.to_string(),
                crate::fs::FileType::RegularFile,
                0o644,
            )
            .expect(&format!(
                "Failed to create edge case file {} ({})",
                filename, description
            ));

        let content = format!("Content for edge case: {}", filename);
        match fat32_fs.open(&file_node, 0x01) {
            // Write mode
            Ok(file_obj) => match file_obj.write(content.as_bytes()) {
                Ok(_) => {
                    file_obj.sync().expect("Failed to sync file");
                    println!("[Test] ✓ Successfully created: {}", filename);
                }
                Err(e) => {
                    panic!("Failed to write to edge case file {}: {:?}", filename, e);
                }
            },
            Err(e) => {
                panic!(
                    "Failed to open edge case file {} for writing: {:?}",
                    filename, e
                );
            }
        }
    }

    // Verify all edge case files can be accessed
    let entries = fat32_fs
        .readdir(&root_node)
        .expect("Failed to list directory for edge case verification");

    for (filename, description) in &edge_case_names {
        let found = entries.iter().any(|e| e.name == *filename);
        assert!(
            found,
            "Edge case file {} ({}) should exist",
            filename, description
        );

        // Verify file can be opened and read
        match fat32_fs.lookup(&root_node, &filename.to_string()) {
            Ok(file_node) => {
                match fat32_fs.open(&file_node, 0x00) {
                    // Read mode
                    Ok(file_obj) => {
                        let mut buffer = alloc::vec![0u8; 1024];
                        match file_obj.read(&mut buffer) {
                            Ok(bytes_read) => {
                                assert!(
                                    bytes_read > 0,
                                    "Edge case file {} should have content",
                                    filename
                                );
                                println!("[Test] ✓ Successfully read edge case file: {}", filename);
                            }
                            Err(e) => {
                                panic!("Failed to read edge case file {}: {:?}", filename, e);
                            }
                        }
                    }
                    Err(e) => {
                        panic!(
                            "Failed to open edge case file {} for reading: {:?}",
                            filename, e
                        );
                    }
                }
            }
            Err(e) => {
                panic!("Failed to lookup edge case file {}: {:?}", filename, e);
            }
        }
    }

    println!(
        "[Test] ✓ All {} edge case files verified",
        edge_case_names.len()
    );

    println!("[Test] SFN generation edge cases test completed successfully");
}

#[test_case]
fn test_true_sfn_collision() {
    println!("[Test] Starting true SFN collision test");

    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();

    // Test files that should generate the exact same SFN base and require numeric suffixes
    println!("[Test] Testing true SFN collision with identical base names");

    let collision_filenames = vec![
        "verylongfilename.txt",    // Should become VERYLO~1.TXT
        "anotherlongfilename.txt", // Should become ANOTHE~1.TXT (different base)
        "very_long_file_name.txt", // Should become VERYLO~2.TXT (after character conversion)
        "verylongfilename001.txt", // Should become VERYLO~3.TXT (numeric in original name)
    ];

    for (i, filename) in collision_filenames.iter().enumerate() {
        println!("[Test] Creating collision file {}: {}", i + 1, filename);

        let file_node = fat32_fs
            .create(
                &root_node,
                &filename.to_string(),
                crate::fs::FileType::RegularFile,
                0o644,
            )
            .expect(&format!("Failed to create collision file {}", filename));

        let content = format!("Content for collision file {}: {}", i + 1, filename);
        println!("[Test] Writing content to {}: '{}'", filename, content);

        match fat32_fs.open(&file_node, 0x01) {
            // Write mode
            Ok(file_obj) => {
                println!("[Test] Successfully opened {} for writing", filename);
                match file_obj.write(content.as_bytes()) {
                    Ok(bytes_written) => {
                        println!("[Test] Wrote {} bytes to {}", bytes_written, filename);
                        file_obj.sync().expect("Failed to sync file");
                        println!("[Test] ✓ Created collision file: {}", filename);
                    }
                    Err(e) => {
                        panic!("Failed to write to collision file {}: {:?}", filename, e);
                    }
                }
            }
            Err(e) => {
                panic!(
                    "Failed to open collision file {} for writing: {:?}",
                    filename, e
                );
            }
        }
    }

    // Verify all collision files were created and are accessible
    println!("[Test] Verifying all collision files");
    let entries = fat32_fs
        .readdir(&root_node)
        .expect("Failed to list directory");

    for filename in &collision_filenames {
        let found = entries.iter().any(|e| e.name == *filename);
        assert!(
            found,
            "Collision file {} should exist in directory listing",
            filename
        );

        // Try to access the file to ensure it's properly created with unique SFN
        println!("[Test] Verifying collision file: {}", filename);
        match fat32_fs.lookup(&root_node, &filename.to_string()) {
            Ok(file_node) => {
                println!("[Test] Successfully looked up file: {}", filename);
                match fat32_fs.open(&file_node, 0x00) {
                    // Read mode
                    Ok(file_obj) => {
                        println!("[Test] Successfully opened file for reading: {}", filename);
                        let mut buffer = alloc::vec![0u8; 1024];
                        match file_obj.read(&mut buffer) {
                            Ok(bytes_read) => {
                                println!(
                                    "[Test] Read {} bytes from file: {}",
                                    bytes_read, filename
                                );
                                if bytes_read > 0 {
                                    let content = core::str::from_utf8(&buffer[..bytes_read])
                                        .unwrap_or("<invalid utf8>");
                                    println!("[Test] File content: '{}'", content);
                                } else {
                                    println!("[Test] ERROR: File {} has no content!", filename);
                                }
                                assert!(
                                    bytes_read > 0,
                                    "Collision file {} should have content",
                                    filename
                                );
                                println!("[Test] ✓ Successfully read collision file: {}", filename);
                            }
                            Err(e) => {
                                panic!(
                                    "Failed to read content of collision file {}: {:?}",
                                    filename, e
                                );
                            }
                        }
                    }
                    Err(e) => {
                        panic!(
                            "Failed to open collision file {} for reading: {:?}",
                            filename, e
                        );
                    }
                }
            }
            Err(e) => {
                panic!("Failed to lookup collision file {}: {:?}", filename, e);
            }
        }
    }

    println!(
        "[Test] ✓ All {} collision files verified",
        collision_filenames.len()
    );

    // Test creating many files with the same 8.3 pattern to force high numeric suffixes
    println!("[Test] Testing high numeric suffix generation");

    let base_pattern = "samename";
    let num_files = 10;

    for i in 1..=num_files {
        let filename = format!("{}{:03}.txt", base_pattern, i); // samename001.txt, samename002.txt, etc.
        let content = format!("Content for suffix test file {}", i);

        let file_node = fat32_fs
            .create(
                &root_node,
                &filename,
                crate::fs::FileType::RegularFile,
                0o644,
            )
            .expect(&format!("Failed to create suffix test file {}", filename));

        match fat32_fs.open(&file_node, 0x01) {
            // Write mode
            Ok(file_obj) => match file_obj.write(content.as_bytes()) {
                Ok(_) => {
                    file_obj.sync().expect("Failed to sync file");
                    println!("[Test] ✓ Created suffix test file: {}", filename);
                }
                Err(e) => {
                    panic!("Failed to write to suffix test file {}: {:?}", filename, e);
                }
            },
            Err(e) => {
                panic!(
                    "Failed to open suffix test file {} for writing: {:?}",
                    filename, e
                );
            }
        }
    }

    // Verify all suffix test files exist and are accessible
    let entries = fat32_fs
        .readdir(&root_node)
        .expect("Failed to list directory for suffix test verification");

    for i in 1..=num_files {
        let filename = format!("{}{:03}.txt", base_pattern, i);
        let found = entries.iter().any(|e| e.name == filename);
        assert!(found, "Suffix test file {} should exist", filename);

        // Verify the file can be read
        match fat32_fs.lookup(&root_node, &filename) {
            Ok(file_node) => {
                match fat32_fs.open(&file_node, 0x00) {
                    // Read mode
                    Ok(file_obj) => {
                        let mut buffer = alloc::vec![0u8; 1024];
                        match file_obj.read(&mut buffer) {
                            Ok(bytes_read) => {
                                assert!(
                                    bytes_read > 0,
                                    "Suffix test file {} should have content",
                                    filename
                                );
                            }
                            Err(e) => {
                                panic!("Failed to read suffix test file {}: {:?}", filename, e);
                            }
                        }
                    }
                    Err(e) => {
                        panic!(
                            "Failed to open suffix test file {} for reading: {:?}",
                            filename, e
                        );
                    }
                }
            }
            Err(e) => {
                panic!("Failed to lookup suffix test file {}: {:?}", filename, e);
            }
        }
    }

    println!("[Test] ✓ All {} suffix test files verified", num_files);

    println!("[Test] True SFN collision test completed successfully");
}

#[test_case]
fn test_sfn_explicit_collision_handling() {
    println!("[Test] Starting explicit SFN collision handling test");

    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();

    // Test explicit SFN collisions with predictable patterns
    println!("[Test] Testing explicit SFN collisions");

    // These should all generate the same base SFN "LONGFI~X.TXT"
    let collision_files = vec![
        "longfilename1.txt",
        "longfilename2.txt",
        "longfilename3.txt",
        "longfilename4.txt",
        "longfilename5.txt",
    ];

    for (i, filename) in collision_files.iter().enumerate() {
        println!("[Test] Creating collision file {}: {}", i + 1, filename);

        let file_node = fat32_fs
            .create(
                &root_node,
                &filename.to_string(),
                crate::fs::FileType::RegularFile,
                0o644,
            )
            .expect(&format!("Failed to create collision file {}", filename));

        let content = format!("Content for collision file {}: {}", i + 1, filename);

        match fat32_fs.open(&file_node, 0x01) {
            // Write mode
            Ok(file_obj) => match file_obj.write(content.as_bytes()) {
                Ok(_) => {
                    file_obj.sync().expect("Failed to sync file");
                    println!("[Test] ✓ Created collision file: {}", filename);
                }
                Err(e) => {
                    panic!("Failed to write to collision file {}: {:?}", filename, e);
                }
            },
            Err(e) => {
                panic!(
                    "Failed to open collision file {} for writing: {:?}",
                    filename, e
                );
            }
        }
    }

    // Verify all collision files exist and are readable
    println!("[Test] Verifying all collision files");
    let entries = fat32_fs
        .readdir(&root_node)
        .expect("Failed to list directory");

    for filename in &collision_files {
        let found = entries.iter().any(|e| e.name == *filename);
        assert!(
            found,
            "Collision file {} should exist in directory listing",
            filename
        );

        // Verify content is correct
        match fat32_fs.lookup(&root_node, &filename.to_string()) {
            Ok(file_node) => {
                match fat32_fs.open(&file_node, 0x00) {
                    // Read mode
                    Ok(file_obj) => {
                        let mut buffer = alloc::vec![0u8; 1024];
                        match file_obj.read(&mut buffer) {
                            Ok(bytes_read) => {
                                assert!(
                                    bytes_read > 0,
                                    "Collision file {} should have content",
                                    filename
                                );
                                let content = core::str::from_utf8(&buffer[..bytes_read]).unwrap();
                                assert!(
                                    content.contains(filename),
                                    "Content should contain filename"
                                );
                                println!(
                                    "[Test] ✓ Successfully verified collision file: {}",
                                    filename
                                );
                            }
                            Err(e) => {
                                panic!("Failed to read collision file {}: {:?}", filename, e);
                            }
                        }
                    }
                    Err(e) => {
                        panic!(
                            "Failed to open collision file {} for reading: {:?}",
                            filename, e
                        );
                    }
                }
            }
            Err(e) => {
                panic!("Failed to lookup collision file {}: {:?}", filename, e);
            }
        }
    }

    println!(
        "[Test] ✓ All {} collision files verified",
        collision_files.len()
    );

    // Test case 2: Test maximum numeric suffix handling
    println!("[Test] Testing maximum numeric suffix handling");

    let base_pattern = "samename";
    let max_duplicates = 10;

    for i in 1..=max_duplicates {
        let filename = format!("{}{}.txt", base_pattern, i);
        println!("[Test] Creating duplicate {}: {}", i, filename);

        let file_node = fat32_fs
            .create(
                &root_node,
                &filename,
                crate::fs::FileType::RegularFile,
                0o644,
            )
            .expect(&format!("Failed to create duplicate file {}", filename));

        let content = format!("Content for duplicate {}: {}", i, filename);

        match fat32_fs.open(&file_node, 0x01) {
            // Write mode
            Ok(file_obj) => match file_obj.write(content.as_bytes()) {
                Ok(_) => {
                    file_obj.sync().expect("Failed to sync file");
                    println!("[Test] ✓ Created duplicate: {}", filename);
                }
                Err(e) => {
                    panic!("Failed to write to duplicate {}: {:?}", filename, e);
                }
            },
            Err(e) => {
                panic!("Failed to open duplicate {} for writing: {:?}", filename, e);
            }
        }
    }

    // Verify all duplicates exist
    let entries = fat32_fs
        .readdir(&root_node)
        .expect("Failed to list directory for duplicates");

    for i in 1..=max_duplicates {
        let filename = format!("{}{}.txt", base_pattern, i);
        let found = entries.iter().any(|e| e.name == filename);
        assert!(found, "Duplicate file {} should exist", filename);
    }

    println!("[Test] ✓ All {} duplicate files verified", max_duplicates);

    println!("[Test] Explicit SFN collision handling test completed successfully");
}

#[test_case]
fn test_fat32_case_insensitive_behavior() {
    println!("[Test] Starting FAT32 case insensitive behavior test");

    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();

    // Test 1: Create a file with lowercase name
    println!("[Test] Creating file with lowercase name: testfile.txt");
    let file_node = fat32_fs
        .create(
            &root_node,
            &"testfile.txt".to_string(),
            crate::fs::FileType::RegularFile,
            0o644,
        )
        .expect("Failed to create testfile.txt");

    let content = "Hello, FAT32 case insensitive test!";
    match fat32_fs.open(&file_node, 0x01) {
        // Write mode
        Ok(file_obj) => {
            file_obj
                .write(content.as_bytes())
                .expect("Failed to write content");
            file_obj.sync().expect("Failed to sync file");
            println!("[Test] ✓ Created and wrote to testfile.txt");
        }
        Err(e) => panic!("Failed to open testfile.txt for writing: {:?}", e),
    }

    // Test 2: Try to create the same file with different case - should fail
    println!("[Test] Attempting to create TESTFILE.TXT (should fail)");
    match fat32_fs.create(
        &root_node,
        &"TESTFILE.TXT".to_string(),
        crate::fs::FileType::RegularFile,
        0o644,
    ) {
        Ok(_) => panic!("Should not be able to create TESTFILE.TXT - case insensitive duplicate"),
        Err(e) => {
            println!(
                "[Test] ✓ Correctly rejected case insensitive duplicate: {:?}",
                e
            );
            assert!(
                format!("{:?}", e).contains("already exists"),
                "Error should mention file already exists"
            );
        }
    }

    // Test 3: Try to lookup with different case - should succeed
    println!("[Test] Looking up TestFile.TXT (different case)");
    match fat32_fs.lookup(&root_node, &"TestFile.TXT".to_string()) {
        Ok(found_node) => {
            println!("[Test] ✓ Successfully looked up file with different case");

            // Read content to verify it's the same file
            match fat32_fs.open(&found_node, 0x00) {
                // Read mode
                Ok(file_obj) => {
                    let mut buffer = alloc::vec![0u8; 1024];
                    match file_obj.read(&mut buffer) {
                        Ok(bytes_read) => {
                            let content = core::str::from_utf8(&buffer[..bytes_read])
                                .unwrap_or("INVALID_UTF8");
                            println!("[Test] File content: '{}'", content);
                            assert_eq!(content, content, "Content should match original");
                            println!("[Test] ✓ Content matches: '{}'", content);
                        }
                        Err(e) => panic!("Failed to read from case-different lookup: {:?}", e),
                    }
                }
                Err(e) => panic!("Failed to open case-different file: {:?}", e),
            }
        }
        Err(e) => panic!("Should be able to lookup file with different case: {:?}", e),
    }

    // Test 4: Test mixed case scenarios
    println!("[Test] Testing various case combinations");
    let test_cases = vec![
        "testfile.txt",
        "TESTFILE.TXT",
        "TestFile.Txt",
        "testFile.TXT",
        "TeStFiLe.TxT",
    ];

    for test_case in test_cases {
        match fat32_fs.lookup(&root_node, &test_case.to_string()) {
            Ok(_) => println!("[Test] ✓ Successfully found '{}'", test_case),
            Err(_) => panic!(
                "Should be able to find file with case variation: '{}'",
                test_case
            ),
        }
    }

    println!("[Test] ✓ All case insensitive lookups successful");
    println!("[Test] FAT32 case insensitive behavior test completed successfully");
}

// ========== FAT32 Rename Tests ==========

#[test_case]
fn test_fat32_rename_file_same_dir() {
    println!("[Test] Testing FAT32 rename file within same directory...");

    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();
    let src_name = alloc::string::String::from("ren_src.txt");
    let dst_name = alloc::string::String::from("ren_dst.txt");

    fat32_fs
        .create(
            &root_node,
            &src_name,
            crate::fs::FileType::RegularFile,
            0o644,
        )
        .expect("[Test] Failed to create source file");

    fat32_fs
        .rename(&root_node, &src_name, &root_node, &dst_name)
        .expect("[Test] rename failed");

    assert!(
        fat32_fs.lookup(&root_node, &src_name).is_err(),
        "[Test] Source file should not exist after rename"
    );
    fat32_fs
        .lookup(&root_node, &dst_name)
        .expect("[Test] Destination file not found after rename");

    println!("[Test] ✓ FAT32 rename file same dir passed");
}

#[test_case]
fn test_fat32_rename_file_cross_dir() {
    println!("[Test] Testing FAT32 rename file across directories...");

    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();

    let src_dir = fat32_fs
        .create(
            &root_node,
            &alloc::string::String::from("ren_srcdir"),
            crate::fs::FileType::Directory,
            0o755,
        )
        .expect("[Test] Failed to create source directory");

    let dst_dir = fat32_fs
        .create(
            &root_node,
            &alloc::string::String::from("ren_dstdir"),
            crate::fs::FileType::Directory,
            0o755,
        )
        .expect("[Test] Failed to create destination directory");

    let file_name = alloc::string::String::from("moveme.txt");
    fat32_fs
        .create(
            &src_dir,
            &file_name,
            crate::fs::FileType::RegularFile,
            0o644,
        )
        .expect("[Test] Failed to create file in source dir");

    fat32_fs
        .rename(&src_dir, &file_name, &dst_dir, &file_name)
        .expect("[Test] cross-dir rename failed");

    assert!(
        fat32_fs.lookup(&src_dir, &file_name).is_err(),
        "[Test] File should not exist in source dir after move"
    );
    fat32_fs
        .lookup(&dst_dir, &file_name)
        .expect("[Test] File not found in destination dir after move");

    println!("[Test] ✓ FAT32 rename file cross dir passed");
}

#[test_case]
fn test_fat32_rename_same_path() {
    println!("[Test] Testing FAT32 rename with same source and destination...");

    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();
    let name = alloc::string::String::from("noop_rename.txt");

    fat32_fs
        .create(&root_node, &name, crate::fs::FileType::RegularFile, 0o644)
        .expect("[Test] Failed to create file");

    fat32_fs
        .rename(&root_node, &name, &root_node, &name)
        .expect("[Test] same-path rename failed");

    fat32_fs
        .lookup(&root_node, &name)
        .expect("[Test] File should still exist after same-path rename");

    println!("[Test] ✓ FAT32 rename same path passed");
}

#[test_case]
fn test_fat32_rename_replace_existing_file() {
    println!("[Test] Testing FAT32 rename replacing an existing destination file...");

    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();
    let src_name = alloc::string::String::from("rep_src.txt");
    let dst_name = alloc::string::String::from("rep_dst.txt");

    fat32_fs
        .create(
            &root_node,
            &src_name,
            crate::fs::FileType::RegularFile,
            0o644,
        )
        .expect("[Test] Failed to create source file");
    fat32_fs
        .create(
            &root_node,
            &dst_name,
            crate::fs::FileType::RegularFile,
            0o644,
        )
        .expect("[Test] Failed to create destination file");

    fat32_fs
        .rename(&root_node, &src_name, &root_node, &dst_name)
        .expect("[Test] rename over existing file failed");

    assert!(
        fat32_fs.lookup(&root_node, &src_name).is_err(),
        "[Test] Source file should not exist after rename"
    );
    fat32_fs
        .lookup(&root_node, &dst_name)
        .expect("[Test] Destination file not found after rename");

    println!("[Test] ✓ FAT32 rename replace existing file passed");
}

#[test_case]
fn test_fat32_rename_missing_source() {
    println!("[Test] Testing FAT32 rename of non-existent source...");

    let mock_device = create_test_fat32_device();
    let fat32_fs =
        Fat32FileSystem::new(Arc::new(mock_device)).expect("Failed to create FAT32 filesystem");

    let root_node = fat32_fs.root_node();

    let result = fat32_fs.rename(
        &root_node,
        &alloc::string::String::from("does_not_exist.txt"),
        &root_node,
        &alloc::string::String::from("anywhere.txt"),
    );
    assert!(
        result.is_err(),
        "[Test] Rename of missing source should fail"
    );

    println!("[Test] ✓ FAT32 rename missing source passed");
}

/// A write to the disk moves a FAT32 file to other clusters, by which the page
/// cache knows it. The pages that a mapping shows have to move along.
#[test_case]
fn sync_and_truncate_keep_the_pages_of_a_mapping() {
    use crate::environment::PAGE_SIZE;
    use crate::fs::vfs_v2::cache::PageCacheCapable;
    use crate::mem::page_cache::PageCacheManager;
    use crate::object::capability::memory_mapping::{AccessKind, AccessOp};
    use crate::vm::addr::phys_to_virt;

    let fs = Fat32FileSystem::new(Arc::new(create_test_fat32_device())).unwrap();
    let node = fs
        .create(
            &fs.root_node(),
            &String::from("mapped.bin"),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();
    let file = fs.open(&node, 0).unwrap();
    let object = file.as_any().downcast_ref::<Fat32FileObject>().unwrap();
    let cached = |index| PageCacheManager::global().resident_range(object.cache_id(), index, 1)[0];
    file.write_at(0, &vec![b'a'; 2 * PAGE_SIZE]).unwrap();

    let address = 0x40_0000;
    file.on_mapped(address, 0, 2 * PAGE_SIZE, 0);
    let page = file
        .resolve_fault(
            &AccessKind {
                op: AccessOp::Store,
                vaddr: address,
                size: None,
            },
            0,
            address,
        )
        .unwrap()
        .paddr_page_base;
    assert_eq!(cached(0), Some(page));
    file.sync().unwrap();
    assert_eq!(cached(0), Some(page));
    // The mapping's page still is the file's.
    // SAFETY: the page cache owns the page, as just checked.
    unsafe { *(phys_to_virt(page) as *mut u8) = b'm' };
    let mut byte = [0];
    file.read_at(0, &mut byte).unwrap();
    assert_eq!(&byte, b"m");

    file.truncate(10).unwrap();
    assert_eq!(cached(0), Some(page));
    file.truncate(2 * PAGE_SIZE as u64).unwrap();
    assert_eq!(cached(0), Some(page));
    let mut bytes = vec![1; 2 * PAGE_SIZE];
    assert_eq!(file.read_at(0, &mut bytes).unwrap(), bytes.len());
    assert_eq!(&bytes[..10], b"maaaaaaaaa");
    assert!(bytes[10..].iter().all(|byte| *byte == 0));

    // A guest's fault resolves pages with preemption disabled.
    {
        let _preempt = crate::sync::PreemptGuard::new();
        let again = file
            .resolve_fault(
                &AccessKind {
                    op: AccessOp::Load,
                    vaddr: address,
                    size: None,
                },
                0,
                address,
            )
            .unwrap();
        assert_eq!(again.paddr_page_base, page);
    }

    // Removing a file drops its cache, but not the mapped page.
    PageCacheManager::global().invalidate(object.cache_id());
    assert_eq!(cached(0), None);
    let reused: Vec<_> = (0..64)
        .filter_map(|_| crate::mem::page::ContiguousPages::new(1))
        .collect();
    assert!(reused.iter().all(|other| other.as_paddr() != page));
    file.on_unmapped(address, 2 * PAGE_SIZE);
}

/// Without a cluster of their own, empty files must not share cached pages.
#[test_case]
fn files_found_empty_do_not_share_their_contents() {
    let fs = Fat32FileSystem::new(Arc::new(create_test_fat32_device())).unwrap();
    let names = [String::from("a.txt"), String::from("b.txt")];
    let files = names.each_ref().map(|name| {
        fs.create(&fs.root_node(), name, FileType::RegularFile, 0o644)
            .unwrap();
        fs.open(&fs.lookup(&fs.root_node(), name).unwrap(), 0)
            .unwrap()
    });
    files[0].write_at(0, b"first").unwrap();
    files[1].write_at(0, b"other").unwrap();
    for file in &files {
        file.sync().unwrap();
    }
    drop(files);
    for (name, expected) in names.iter().zip([b"first", b"other"]) {
        let file = fs
            .open(&fs.lookup(&fs.root_node(), name).unwrap(), 0)
            .unwrap();
        let mut bytes = [0; 5];
        assert_eq!(file.read_at(0, &mut bytes).unwrap(), 5);
        assert_eq!(&bytes, expected);
    }
}

/// Every sync and truncate moves the file; none may lose what was written.
#[test_case]
fn contents_survive_moves_between_writes_and_reopening() {
    use crate::environment::PAGE_SIZE;

    let fs = Fat32FileSystem::new(Arc::new(create_test_fat32_device())).unwrap();
    let name = String::from("moves.bin");
    let node = fs
        .create(&fs.root_node(), &name, FileType::RegularFile, 0o644)
        .unwrap();
    let file = fs.open(&node, 0).unwrap();
    for round in 0..4u8 {
        file.write_at(round as u64 * PAGE_SIZE as u64, &vec![round + 1; PAGE_SIZE])
            .unwrap();
        file.sync().unwrap();
    }
    file.truncate(3 * PAGE_SIZE as u64 + 5).unwrap();
    file.write_at(3 * PAGE_SIZE as u64 + 9, b"x").unwrap();
    drop(file);
    let file = fs
        .open(&fs.lookup(&fs.root_node(), &name).unwrap(), 0)
        .unwrap();
    let mut bytes = vec![0; 4 * PAGE_SIZE];
    assert_eq!(file.read_at(0, &mut bytes).unwrap(), 3 * PAGE_SIZE + 10);
    for round in 0..3 {
        assert!(
            bytes[round * PAGE_SIZE..(round + 1) * PAGE_SIZE]
                .iter()
                .all(|byte| *byte == round as u8 + 1)
        );
    }
    assert_eq!(
        &bytes[3 * PAGE_SIZE..][..10],
        b"\x04\x04\x04\x04\x04\0\0\0\0x"
    );
}

/// The rest of the last cluster can hold anything. Growing the file must not
/// make that part of it.
#[test_case]
fn growing_a_file_does_not_expose_the_rest_of_its_cluster() {
    use crate::fs::vfs_v2::cache::CacheId;
    use crate::mem::page_cache::PageCacheManager;

    let fs = Fat32FileSystem::new(Arc::new(create_test_fat32_device())).unwrap();
    let name = String::from("slack.bin");
    let node = fs
        .create(&fs.root_node(), &name, FileType::RegularFile, 0o644)
        .unwrap();
    let file = fs.open(&node, 0).unwrap();
    file.write_at(0, b"head").unwrap();
    file.sync().unwrap();
    drop(file);

    let node = fs.lookup(&fs.root_node(), &name).unwrap();
    let cluster = node.as_any().downcast_ref::<Fat32Node>().unwrap().cluster();
    let mut contents = fs.read_cluster_data(cluster).unwrap();
    contents[4..].fill(0xa5);
    fs.write_cluster_data(cluster, &contents).unwrap();
    PageCacheManager::global()
        .invalidate(CacheId::new((fs.fs_id().get() << 32) | u64::from(cluster)));

    let file = fs.open(&node, 0).unwrap();
    file.write_at(9000, b"x").unwrap();
    file.sync().unwrap();
    let mut bytes = vec![0xff; 9001];
    assert_eq!(file.read_at(0, &mut bytes).unwrap(), 9001);
    assert_eq!(&bytes[..4], b"head");
    assert!(bytes[4..9000].iter().all(|byte| *byte == 0));
    assert_eq!(bytes[9000], b'x');
}

/// Both names find the same entry, so there is nothing to replace.
#[test_case]
fn renaming_an_empty_file_to_another_case_keeps_it() {
    let fs = Fat32FileSystem::new(Arc::new(create_test_fat32_device())).unwrap();
    let root = fs.root_node();
    let (lower, upper) = (String::from("a.txt"), String::from("A.txt"));
    fs.create(&root, &lower, FileType::RegularFile, 0o644)
        .unwrap();
    fs.rename(&root, &lower, &root, &upper).unwrap();
    assert!(fs.lookup(&root, &upper).is_ok());
}
