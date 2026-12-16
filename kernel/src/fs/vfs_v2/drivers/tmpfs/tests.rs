#[cfg(test)]
mod tests {
    use super::super::parse_tmpfs_size_option;
    use crate::fs::drivers::tmpfs::TmpFS;
    use crate::fs::vfs_v2::manager::VfsManager;
    use crate::fs::{FileSystemErrorKind, FileType};
    use crate::object::capability::StreamError;
    use alloc::string::ToString;

    fn assert_no_space_error(error: StreamError) {
        match error {
            StreamError::NoSpace => {}
            StreamError::FileSystemError(error) => {
                assert!(matches!(error.kind, FileSystemErrorKind::NoSpace));
            }
            other => panic!("expected no space error, got {:?}", other),
        }
    }

    #[test_case]
    fn test_tmpfs_accepts_linux_mount_identity_and_security_options() {
        use crate::fs::FileSystemDriver;
        use crate::fs::vfs_v2::core::FileSystemOperations;
        let driver = crate::fs::drivers::tmpfs::TmpFSDriver;
        let fs = driver
            .create_from_option_string("mode=0700,uid=0,gid=1000,nodev,noexec,nosuid,size=4M")
            .unwrap();
        let root = fs.root_node();
        let metadata = root.metadata().unwrap();
        assert!(
            metadata.permissions.readable()
                && metadata.permissions.writable()
                && metadata.permissions.executable()
        );
        let owner = root.owner_identity().unwrap();
        assert_eq!(owner.principal.0, 0);
        assert_eq!(owner.group.0, 1000);
        assert!(driver.create_from_option_string("size=1M,bogus").is_err());
        assert!(
            driver
                .create_from_option_string("size=1M,mode=0999")
                .is_err()
        );
    }

    #[test_case]
    fn test_character_device_write_failure_is_not_zero_byte_success() {
        use crate::device::{DeviceType, manager::DeviceManager};
        use crate::fs::vfs_v2::core::FileSystemOperations;
        use alloc::sync::Arc;
        let manager = DeviceManager::get_manager();
        let id = manager.register_device_with_name(
            "tmpfs-rejected-write-test".into(),
            Arc::new(crate::random::RandomCharDevice::new()),
        );
        let fs = TmpFS::new(0);
        let node = fs
            .create(
                &fs.root_node(),
                &"random".into(),
                FileType::CharDevice(crate::fs::DeviceFileInfo {
                    device_id: id,
                    device_type: DeviceType::Char,
                }),
                0o666,
            )
            .unwrap();
        let file = fs.open(&node, 2).unwrap();
        assert!(
            matches!(file.write(b"uncredited seed"),Err(StreamError::FileSystemError(error)) if error.kind==FileSystemErrorKind::IoError)
        );
        // A rejected write leaves the read side usable and doesn't pretend to
        // have accepted or credited caller-controlled entropy.
        assert_eq!(file.read(&mut [0u8; 32]).unwrap(), 32);
        drop(file);
        assert!(manager.unregister_device(id).is_some());
    }

    #[test_case]
    fn test_xattrs_are_inode_owned_and_atomic() {
        use crate::fs::vfs_v2::{
            core::FileSystemOperations,
            xattr::{Error, SetMode},
        };
        let fs = TmpFS::new(0);
        let root = fs.root_node();
        let node = fs
            .create(&root, &"a".to_string(), FileType::RegularFile, 0o644)
            .unwrap();
        assert_eq!(node.get_xattr(b"user.a"), Err(Error::Missing));
        node.set_xattr(b"user.a", b"\0binary\xff", SetMode::Create)
            .unwrap();
        assert_eq!(
            node.set_xattr(b"user.a", b"wrong", SetMode::Create),
            Err(Error::Exists)
        );
        assert_eq!(
            node.set_xattr(b"user.b", b"wrong", SetMode::Replace),
            Err(Error::Missing)
        );
        assert_eq!(node.get_xattr(b"user.a").unwrap(), b"\0binary\xff");
        node.set_xattr(b"user.a", b"", SetMode::Replace).unwrap();
        assert_eq!(node.list_xattrs().unwrap(), alloc::vec![b"user.a".to_vec()]);
        fs.remove(&root, &"a".to_string()).unwrap();
        let replacement = fs
            .create(&root, &"a".to_string(), FileType::RegularFile, 0o644)
            .unwrap();
        assert_eq!(replacement.get_xattr(b"user.a"), Err(Error::Missing));
        assert_eq!(node.get_xattr(b"user.a").unwrap(), b"");
        node.remove_xattr(b"user.a").unwrap();
        assert_eq!(node.remove_xattr(b"user.a"), Err(Error::Missing));
    }

    #[test_case]
    fn test_xattrs_charge_tmpfs_quota_and_release_on_remove_and_drop() {
        use crate::fs::vfs_v2::{
            core::FileSystemOperations,
            xattr::{Error, SetMode},
        };
        let fs = TmpFS::new(16);
        let root = fs.root_node();
        let a = fs
            .create(&root, &"a".to_string(), FileType::RegularFile, 0o644)
            .unwrap();
        let b = fs
            .create(&root, &"b".to_string(), FileType::RegularFile, 0o644)
            .unwrap();
        a.set_xattr(b"user.a", b"1234567890", SetMode::Upsert)
            .unwrap();
        assert_eq!(
            b.set_xattr(b"user.b", b"", SetMode::Upsert),
            Err(Error::NoSpace)
        );
        assert_eq!(
            a.set_xattr(b"user.a", b"12345678901", SetMode::Replace),
            Err(Error::NoSpace)
        );
        assert_eq!(a.get_xattr(b"user.a").unwrap(), b"1234567890");
        a.set_xattr(b"user.a", b"", SetMode::Replace).unwrap();
        b.set_xattr(b"user.b", b"1234", SetMode::Create).unwrap();
        b.remove_xattr(b"user.b").unwrap();
        fs.remove(&root, &"a".to_string()).unwrap();
        drop(a);
        b.set_xattr(b"user.b", b"1234567890", SetMode::Create)
            .unwrap();
    }

    #[test_case]
    fn test_xattr_bounds_and_binary_names() {
        use crate::fs::vfs_v2::{
            core::FileSystemOperations,
            xattr::{self, Error, SetMode},
        };
        let fs = TmpFS::new(0);
        let node = fs.root_node();
        for name in [b"".as_slice(), b"bad\0name", &alloc::vec![b'x'; 256]] {
            assert_eq!(
                node.set_xattr(name, b"", SetMode::Upsert),
                Err(Error::InvalidName)
            );
        }
        assert_eq!(
            node.set_xattr(
                b"user.a",
                &alloc::vec![0; xattr::MAX_VALUE+1],
                SetMode::Upsert
            ),
            Err(Error::TooLarge)
        );
        node.set_xattr(
            b"user.\xff",
            &alloc::vec![0; xattr::MAX_VALUE],
            SetMode::Upsert,
        )
        .unwrap();
        assert_eq!(
            node.get_xattr(b"user.\xff").unwrap().len(),
            xattr::MAX_VALUE
        );
        node.remove_xattr(b"user.\xff").unwrap();
        for i in 0..xattr::MAX_NODE_ATTRIBUTES {
            node.set_xattr(alloc::format!("user.{i}").as_bytes(), b"", SetMode::Create)
                .unwrap();
        }
        assert_eq!(
            node.set_xattr(b"user.extra", b"", SetMode::Create),
            Err(Error::NoSpace)
        );
        node.set_xattr(b"user.0", b"replacement", SetMode::Replace)
            .unwrap();
    }

    /// Test tmpfs size option parsing.
    #[test_case]
    fn test_tmpfs_size_option_parsing() {
        assert_eq!(parse_tmpfs_size_option("size=32M"), Some(32 * 1024 * 1024));
        assert_eq!(
            parse_tmpfs_size_option("mode=1777,size=1G"),
            Some(1024 * 1024 * 1024)
        );
        assert_eq!(parse_tmpfs_size_option("size=4K"), Some(4 * 1024));
        assert_eq!(parse_tmpfs_size_option("size=4096"), Some(4096));
        assert_eq!(parse_tmpfs_size_option("mode=1777"), None);
    }

    /// Test that regular file writes are bounded by the tmpfs memory limit.
    #[test_case]
    fn test_memory_limit_enforced_for_regular_file_writes() {
        let tmpfs = TmpFS::new(8);
        let vfs = VfsManager::new_with_root(tmpfs);

        vfs.create_file("/limited.txt", FileType::RegularFile)
            .unwrap();
        let file = vfs.open("/limited.txt", 0x02).unwrap();
        if let crate::object::KernelObject::File(file_obj) = file {
            assert_eq!(file_obj.write(b"12345678").unwrap(), 8);
            assert_no_space_error(file_obj.write(b"9").unwrap_err());
        }
    }

    /// Test that truncation growth is bounded and shrink frees tmpfs memory.
    #[test_case]
    fn test_memory_limit_enforced_for_truncate_growth() {
        let tmpfs = TmpFS::new(8);
        let vfs = VfsManager::new_with_root(tmpfs);

        vfs.create_file("/limited.txt", FileType::RegularFile)
            .unwrap();
        let file = vfs.open("/limited.txt", 0x02).unwrap();
        if let crate::object::KernelObject::File(file_obj) = file {
            file_obj.write(b"12345678").unwrap();
            assert_no_space_error(file_obj.truncate(9).unwrap_err());
            file_obj.truncate(4).unwrap();
            file_obj.truncate(8).unwrap();
            assert_no_space_error(file_obj.truncate(9).unwrap_err());
        }
    }

    #[test_case]
    fn test_truncate_preserves_cursor_and_failed_growth_preserves_contents() {
        use crate::fs::vfs_v2::core::FileSystemOperations;

        let tmpfs = TmpFS::new(8);
        let node = tmpfs
            .create(
                &tmpfs.root_node(),
                &"truncate".to_string(),
                FileType::RegularFile,
                0o644,
            )
            .unwrap();
        let file = tmpfs.open(&node, 0).unwrap();
        file.write(b"abcdefgh").unwrap();
        file.seek_signed(123, 0).unwrap();
        file.truncate(4).unwrap();
        assert_eq!(file.seek_signed(0, 1).unwrap(), 123);
        file.truncate(8).unwrap();
        assert_eq!(file.seek_signed(0, 1).unwrap(), 123);
        assert_no_space_error(file.truncate(9).unwrap_err());
        assert!(matches!(file.truncate(u64::MAX),
            Err(StreamError::FileSystemError(error))
            if error.kind == FileSystemErrorKind::ValueOverflow));
        assert!(matches!(file.write_at(isize::MAX as u64, b"X"),
            Err(StreamError::FileSystemError(error))
            if error.kind == FileSystemErrorKind::ValueOverflow));
        assert_eq!(file.metadata().unwrap().size, 8);
        assert_eq!(file.seek_signed(0, 1).unwrap(), 123);
        let mut bytes = [1; 8];
        assert_eq!(file.read_at(0, &mut bytes).unwrap(), 8);
        assert_eq!(&bytes, b"abcd\0\0\0\0");
    }

    #[test_case]
    fn test_sparse_truncate_only_clears_existing_pages() {
        use crate::fs::vfs_v2::core::FileSystemOperations;

        let tmpfs = TmpFS::new(0);
        let node = tmpfs
            .create(
                &tmpfs.root_node(),
                &"sparse-truncate".to_string(),
                FileType::RegularFile,
                0o644,
            )
            .unwrap();
        let file = tmpfs.open(&node, 0).unwrap();
        file.write(b"abcd").unwrap();
        // Only two pages exist despite a near-address-limit logical length.
        // Truncating it must neither scan nor allocate all the intervening holes.
        let far = isize::MAX as u64 - 1;
        assert_eq!(file.write_at(far, b"X").unwrap(), 1);
        assert_eq!(file.metadata().unwrap().size, isize::MAX as usize);
        file.truncate(2).unwrap();
        assert_eq!(file.seek_signed(0, 1).unwrap(), 4);
        file.truncate(far + 1).unwrap();
        let mut last = [1];
        assert_eq!(file.read_at(far, &mut last).unwrap(), 1);
        assert_eq!(last, [0]);
        file.truncate(6).unwrap();
        let mut prefix = [1; 6];
        assert_eq!(file.read_at(0, &mut prefix).unwrap(), 6);
        assert_eq!(&prefix, b"ab\0\0\0\0");
        file.truncate(0).unwrap();
        file.truncate(6).unwrap();
        assert_eq!(file.read_at(0, &mut prefix).unwrap(), 6);
        assert_eq!(prefix, [0; 6]);
    }

    #[test_case]
    fn test_append_tracks_shared_eof_and_keeps_failed_write_cursor() {
        use crate::fs::vfs_v2::core::FileSystemOperations;

        let tmpfs = TmpFS::new(8);
        let node = tmpfs
            .create(
                &tmpfs.root_node(),
                &"append".to_string(),
                FileType::RegularFile,
                0o644,
            )
            .unwrap();
        let first = tmpfs.open(&node, 0).unwrap();
        let second = tmpfs.open(&node, 0).unwrap();
        let duplicate = first.clone();
        assert_eq!(first.append(b"ab").unwrap(), 2);
        assert_eq!(second.append(b"cd").unwrap(), 2);
        first.seek_signed(0, 0).unwrap();
        assert_eq!(duplicate.append(b"ef").unwrap(), 2);
        assert_eq!(first.seek_signed(0, 1).unwrap(), 6);
        assert_eq!(second.seek_signed(0, 1).unwrap(), 4);
        assert_eq!(second.write_at(1, b"B").unwrap(), 1);
        assert_eq!(second.seek_signed(0, 1).unwrap(), 4);
        first.truncate(3).unwrap();
        assert_eq!(second.append(b"gh").unwrap(), 2);
        assert_eq!(second.seek_signed(0, 1).unwrap(), 5);
        assert_no_space_error(second.append(b"over").unwrap_err());
        assert_eq!(second.seek_signed(0, 1).unwrap(), 5);
        first.seek_signed(1, 0).unwrap();
        assert_eq!(first.append(b"").unwrap(), 0);
        assert_eq!(first.seek_signed(0, 1).unwrap(), 1);
        let mut bytes = [0; 8];
        assert_eq!(first.read_at(0, &mut bytes).unwrap(), 5);
        assert_eq!(&bytes[..5], b"aBcgh");
    }

    #[test_case]
    fn test_signed_seek_checks_range_and_supports_holes() {
        use crate::fs::vfs_v2::core::FileSystemOperations;

        let tmpfs = TmpFS::new(0);
        let node = tmpfs
            .create(
                &tmpfs.root_node(),
                &"seek".to_string(),
                FileType::RegularFile,
                0o644,
            )
            .unwrap();
        let file = tmpfs.open(&node, 0).unwrap();
        assert_eq!(file.seek_signed(3, 0).unwrap(), 3);
        assert!(matches!(
            file.seek_signed(i64::MIN, 1),
            Err(StreamError::InvalidArgument)
        ));
        assert!(matches!(
            file.seek_signed(-4, 1),
            Err(StreamError::InvalidArgument)
        ));
        assert!(matches!(
            file.seek_signed(0, 3),
            Err(StreamError::InvalidArgument)
        ));
        assert_eq!(file.seek_signed(0, 1).unwrap(), 3);
        assert!(matches!(
            file.seek_signed(i64::MAX, 1),
            Err(StreamError::FileSystemError(error)) if error.kind == FileSystemErrorKind::ValueOverflow
        ));
        assert_eq!(file.seek_signed(0, 1).unwrap(), 3);
        assert_eq!(file.write(b"Z").unwrap(), 1);
        assert_eq!(file.seek_signed(-1, 2).unwrap(), 3);
        let mut bytes = [1; 4];
        assert_eq!(file.read_at(0, &mut bytes).unwrap(), 4);
        assert_eq!(&bytes, b"\0\0\0Z");
        assert_eq!(file.seek_signed(i64::MAX, 0).unwrap(), i64::MAX as u64);
        assert!(matches!(
            file.seek_signed(1, 1),
            Err(StreamError::FileSystemError(error)) if error.kind == FileSystemErrorKind::ValueOverflow
        ));
        assert_eq!(file.seek_signed(0, 1).unwrap(), i64::MAX as u64);
    }

    /// Test basic hard link creation and functionality
    #[test_case]
    fn test_hardlink_basic() {
        // Create TmpFS and VFS manager
        let tmpfs = TmpFS::new(0); // Unlimited memory
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create a test file
        vfs.create_file("/testfile.txt", FileType::RegularFile)
            .unwrap();

        // Write some content to the file
        let file = vfs.open("/testfile.txt", 0x02).unwrap(); // Write mode
        if let crate::object::KernelObject::File(file_obj) = file {
            file_obj.write(b"Hello, hardlink test!").unwrap();
        }

        // Create a hard link
        vfs.create_hardlink("/testfile.txt", "/hardlink.txt")
            .unwrap();

        // Verify both files exist and have the same content
        let original = vfs
            .open("/testfile.txt", scarlet_abi::fs::VFS_O_RDONLY)
            .unwrap(); // Read mode
        let hardlink = vfs
            .open("/hardlink.txt", scarlet_abi::fs::VFS_O_RDONLY)
            .unwrap(); // Read mode

        if let (
            crate::object::KernelObject::File(orig_obj),
            crate::object::KernelObject::File(link_obj),
        ) = (original, hardlink)
        {
            let mut orig_buf = [0u8; 64];
            let mut link_buf = [0u8; 64];

            let orig_len = orig_obj.read(&mut orig_buf).unwrap();
            let link_len = link_obj.read(&mut link_buf).unwrap();

            assert_eq!(orig_len, link_len);
            assert_eq!(&orig_buf[..orig_len], &link_buf[..link_len]);
        }
    }

    /// Test that modifying content through one hardlink affects the other
    #[test_case]
    fn test_hardlink_shared_content() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create file and hardlink
        vfs.create_file("/original.txt", FileType::RegularFile)
            .unwrap();
        vfs.create_hardlink("/original.txt", "/link.txt").unwrap();

        // Write through the hardlink
        let link_file = vfs.open("/link.txt", 0x02).unwrap(); // Write mode
        if let crate::object::KernelObject::File(file_obj) = link_file {
            file_obj.write(b"Modified through hardlink").unwrap();
        }

        // Read through the original
        let orig_file = vfs
            .open("/original.txt", scarlet_abi::fs::VFS_O_RDONLY)
            .unwrap(); // Read mode
        if let crate::object::KernelObject::File(file_obj) = orig_file {
            let mut buf = [0u8; 64];
            let len = file_obj.read(&mut buf).unwrap();
            let content = core::str::from_utf8(&buf[..len]).unwrap();
            assert_eq!(content, "Modified through hardlink");
        }
    }

    /// Test that removing one hardlink preserves the shared file content.
    #[test_case]
    fn test_hardlink_remove_preserves_content() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        vfs.create_file("/original.txt", FileType::RegularFile)
            .unwrap();
        let original = vfs.open("/original.txt", 0x02).unwrap();
        if let crate::object::KernelObject::File(file_obj) = original {
            file_obj.write(b"content survives unlink").unwrap();
        }

        vfs.create_hardlink("/original.txt", "/link.txt").unwrap();
        vfs.remove("/original.txt").unwrap();

        let link = vfs
            .open("/link.txt", scarlet_abi::fs::VFS_O_RDONLY)
            .unwrap();
        if let crate::object::KernelObject::File(file_obj) = link {
            let mut buf = [0u8; 64];
            let len = file_obj.read(&mut buf).unwrap();
            assert_eq!(&buf[..len], b"content survives unlink");
        }

        let (entry, _) = vfs.mount_tree.resolve_path("/link.txt").unwrap();
        let metadata = entry.node().metadata().unwrap();
        assert_eq!(metadata.link_count, 1);
    }

    #[test_case]
    fn test_unlink_open_descriptions_keep_data_and_quota_until_final_node_drop() {
        use crate::fs::vfs_v2::cache::CacheId;
        use crate::fs::vfs_v2::core::FileSystemOperations;
        use crate::mem::page_cache::PageCacheManager;

        let tmpfs = TmpFS::new(8);
        let fs_id = tmpfs.fs_id().get();
        let vfs = VfsManager::new_with_root(tmpfs);
        vfs.create_file("/same", FileType::RegularFile).unwrap();
        let original = vfs.open("/same", 0x02).unwrap();
        original.as_stream().unwrap().write(b"keep").unwrap();
        let duplicate = original.clone();
        let separate = vfs.open("/same", 0x02).unwrap();
        let old_id = original.as_file().unwrap().metadata().unwrap().file_id;
        let old_cache = CacheId::new((fs_id << 32) | (old_id & 0xFFFF_FFFF));
        drop(original);
        vfs.remove("/same").unwrap();
        assert_eq!(
            duplicate.as_file().unwrap().metadata().unwrap().link_count,
            0
        );
        let mut bytes = [0; 4];
        assert_eq!(
            duplicate.as_file().unwrap().read_at(0, &mut bytes).unwrap(),
            4
        );
        assert_eq!(&bytes, b"keep");
        vfs.create_file("/same", FileType::RegularFile).unwrap();
        let replacement = vfs.open("/same", 0x02).unwrap();
        assert_ne!(
            replacement.as_file().unwrap().metadata().unwrap().file_id,
            old_id
        );
        replacement.as_stream().unwrap().write(b"NEW!").unwrap();
        // The unlinked file still consumes its quota and remains writable.
        assert_no_space_error(replacement.as_file().unwrap().truncate(5).unwrap_err());
        assert_eq!(duplicate.as_file().unwrap().write_at(0, b"K").unwrap(), 1);
        assert_eq!(
            separate.as_file().unwrap().read_at(0, &mut bytes).unwrap(),
            4
        );
        assert_eq!(&bytes, b"Keep");
        assert_eq!(
            replacement
                .as_file()
                .unwrap()
                .read_at(0, &mut bytes)
                .unwrap(),
            4
        );
        assert_eq!(&bytes, b"NEW!");
        drop(duplicate);
        assert_no_space_error(replacement.as_file().unwrap().truncate(5).unwrap_err());
        assert_eq!(
            PageCacheManager::global().cached_object_size(old_cache),
            Some(4)
        );
        drop(separate);
        assert_eq!(
            PageCacheManager::global().cached_object_size(old_cache),
            None
        );
        replacement.as_file().unwrap().truncate(8).unwrap();
    }

    #[test_case]
    fn test_tmpfs_final_node_drop_reclaims_cache_after_filesystem_teardown() {
        use crate::fs::vfs_v2::cache::CacheId;
        use crate::fs::vfs_v2::core::FileSystemOperations;
        use crate::mem::page_cache::PageCacheManager;

        let tmpfs = TmpFS::new(0);
        let node = tmpfs
            .create(
                &tmpfs.root_node(),
                &"drop".to_string(),
                FileType::RegularFile,
                0o600,
            )
            .unwrap();
        let cache = CacheId::new((tmpfs.fs_id().get() << 32) | (node.id() & 0xFFFF_FFFF));
        let file = tmpfs.open(&node, 0).unwrap();
        file.write(b"owned").unwrap();
        drop(file);
        assert_eq!(
            PageCacheManager::global().cached_object_size(cache),
            Some(5)
        );
        drop(tmpfs); // Weak filesystem reference can no longer be upgraded.
        assert_eq!(
            PageCacheManager::global().cached_object_size(cache),
            Some(5)
        );
        drop(node);
        assert_eq!(PageCacheManager::global().cached_object_size(cache), None);
    }

    #[test_case]
    fn test_unlinked_node_final_drop_preserves_live_page_pin() {
        use crate::fs::vfs_v2::cache::CacheId;
        use crate::fs::vfs_v2::core::FileSystemOperations;
        use crate::mem::page_cache::PageCacheManager;
        use crate::vm::addr::phys_to_virt;

        let tmpfs = TmpFS::new(0);
        let node = tmpfs
            .create(
                &tmpfs.root_node(),
                &"pinned".to_string(),
                FileType::RegularFile,
                0o600,
            )
            .unwrap();
        let cache = CacheId::new((tmpfs.fs_id().get() << 32) | (node.id() & 0xFFFF_FFFF));
        let file = tmpfs.open(&node, 0).unwrap();
        file.write(b"pinned").unwrap();
        let pin = PageCacheManager::global()
            .pin_or_load(cache, 0, |_| Err("must already be cached"))
            .unwrap();
        tmpfs
            .remove(&tmpfs.root_node(), &"pinned".to_string())
            .unwrap();
        drop(file);
        drop(node);
        assert_eq!(PageCacheManager::global().cached_object_size(cache), None);
        assert_eq!(
            PageCacheManager::global().try_get_pinned(cache, 0),
            Some(pin.paddr())
        );
        PageCacheManager::global().unpin(cache, 0);
        let bytes =
            unsafe { core::slice::from_raw_parts(phys_to_virt(pin.paddr()) as *const u8, 6) };
        assert_eq!(bytes, b"pinned");
        drop(pin);
        assert_eq!(PageCacheManager::global().try_get_pinned(cache, 0), None);
    }

    /// Test hardlink link count metadata
    #[test_case]
    fn test_hardlink_link_count() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create a file
        vfs.create_file("/file.txt", FileType::RegularFile).unwrap();

        // Get initial metadata
        let (entry, _) = vfs.mount_tree.resolve_path("/file.txt").unwrap();
        let initial_metadata = entry.node().metadata().unwrap();
        assert_eq!(initial_metadata.link_count, 1);

        // Create hardlink
        vfs.create_hardlink("/file.txt", "/link1.txt").unwrap();

        // Check link count increased
        let updated_metadata = entry.node().metadata().unwrap();
        assert_eq!(updated_metadata.link_count, 2);

        // Create another hardlink
        vfs.create_hardlink("/file.txt", "/link2.txt").unwrap();

        // Check link count increased again
        let final_metadata = entry.node().metadata().unwrap();
        assert_eq!(final_metadata.link_count, 3);
    }

    /// Test hardlink error conditions
    #[test_case]
    fn test_hardlink_errors() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Test linking to non-existent file
        let result = vfs.create_hardlink("/nonexistent.txt", "/link.txt");
        assert!(result.is_err());
        if let Err(e) = result {
            assert!(matches!(e.kind, FileSystemErrorKind::NotFound));
        }

        // Create a directory and try to hardlink it
        vfs.create_file("/testdir", FileType::Directory).unwrap();
        let result = vfs.create_hardlink("/testdir", "/dirlink");
        assert!(result.is_err());
        if let Err(e) = result {
            assert!(matches!(e.kind, FileSystemErrorKind::InvalidOperation));
        }

        // Create a file and try to link to existing name
        vfs.create_file("/original.txt", FileType::RegularFile)
            .unwrap();
        vfs.create_file("/existing.txt", FileType::RegularFile)
            .unwrap();
        let result = vfs.create_hardlink("/original.txt", "/existing.txt");
        assert!(result.is_err());
        if let Err(e) = result {
            assert!(matches!(e.kind, FileSystemErrorKind::FileExists));
        }
    }

    /// Test hardlinks in subdirectories
    #[test_case]
    fn test_hardlink_subdirectories() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create directory structure
        vfs.create_file("/subdir", FileType::Directory).unwrap();
        vfs.create_file("/subdir/file.txt", FileType::RegularFile)
            .unwrap();
        vfs.create_file("/another", FileType::Directory).unwrap();

        // Write some content
        let file = vfs.open("/subdir/file.txt", 0x02).unwrap();
        if let crate::object::KernelObject::File(file_obj) = file {
            file_obj.write(b"Subdirectory file").unwrap();
        }

        // Create hardlink in different directory
        vfs.create_hardlink("/subdir/file.txt", "/another/hardlink.txt")
            .unwrap();

        // Verify content is accessible from both paths
        let orig = vfs
            .open("/subdir/file.txt", scarlet_abi::fs::VFS_O_RDONLY)
            .unwrap();
        let link = vfs
            .open("/another/hardlink.txt", scarlet_abi::fs::VFS_O_RDONLY)
            .unwrap();

        if let (
            crate::object::KernelObject::File(orig_obj),
            crate::object::KernelObject::File(link_obj),
        ) = (orig, link)
        {
            let mut orig_buf = [0u8; 32];
            let mut link_buf = [0u8; 32];

            let orig_len = orig_obj.read(&mut orig_buf).unwrap();
            let link_len = link_obj.read(&mut link_buf).unwrap();

            assert_eq!(orig_len, link_len);
            assert_eq!(&orig_buf[..orig_len], b"Subdirectory file");
            assert_eq!(&orig_buf[..orig_len], &link_buf[..link_len]);
        }
    }

    /// Test that hardlinks share the same file ID
    #[test_case]
    fn test_hardlink_same_file_id() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create file and hardlink
        vfs.create_file("/original.txt", FileType::RegularFile)
            .unwrap();
        vfs.create_hardlink("/original.txt", "/hardlink.txt")
            .unwrap();

        // Get metadata for both
        let (orig_entry, _) = vfs.mount_tree.resolve_path("/original.txt").unwrap();
        let (link_entry, _) = vfs.mount_tree.resolve_path("/hardlink.txt").unwrap();

        let orig_metadata = orig_entry.node().metadata().unwrap();
        let link_metadata = link_entry.node().metadata().unwrap();

        // Should have same file ID (same underlying file)
        assert_eq!(orig_metadata.file_id, link_metadata.file_id);

        // Should have same size
        assert_eq!(orig_metadata.size, link_metadata.size);

        // Both should show link count of 2
        assert_eq!(orig_metadata.link_count, 2);
        assert_eq!(link_metadata.link_count, 2);
    }

    // ===== SYMBOLIC LINK TESTS =====

    /// Test basic symbolic link creation and target reading
    #[test_case]
    fn test_symlink_basic() {
        use crate::fs::vfs_v2::manager::PathResolutionOptions;

        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create a target file
        vfs.create_file("/target.txt", FileType::RegularFile)
            .unwrap();

        // Create symbolic link
        vfs.create_symlink("/symlink.txt", "/target.txt").unwrap();

        // Use no_follow option to get the symlink itself, not the target
        let (symlink_entry, _) = vfs
            .resolve_path_with_options("/symlink.txt", &PathResolutionOptions::no_follow())
            .unwrap();
        let symlink_node = symlink_entry.node();

        // Debug output
        let metadata = symlink_node.metadata().unwrap();
        crate::println!("Debug: symlink metadata: {:?}", metadata);
        let file_type = symlink_node.file_type().unwrap();
        crate::println!("Debug: symlink file_type: {:?}", file_type);

        // Verify it's a symbolic link
        assert!(symlink_node.is_symlink().unwrap());
        assert!(matches!(
            symlink_node.file_type().unwrap(),
            FileType::SymbolicLink(_)
        ));

        // Read the target
        let target = symlink_node.read_link().unwrap();
        assert_eq!(target, "/target.txt");

        // Also test that normal resolution follows the symlink
        let (target_entry, _) = vfs.resolve_path("/symlink.txt").unwrap();
        let target_node = target_entry.node();
        assert_eq!(target_node.file_type().unwrap(), FileType::RegularFile);
    }

    /// Test symlink with relative path
    #[test_case]
    fn test_symlink_relative_path() {
        use crate::fs::vfs_v2::manager::PathResolutionOptions;

        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create directory and file
        vfs.create_file("/subdir", FileType::Directory).unwrap();
        vfs.create_file("/subdir/target.txt", FileType::RegularFile)
            .unwrap();

        // Create symbolic link with relative path
        vfs.create_symlink("/subdir/link_to_target.txt", "target.txt")
            .unwrap();

        // Use no_follow to get the symlink itself
        let (symlink_entry, _) = vfs
            .resolve_path_with_options(
                "/subdir/link_to_target.txt",
                &PathResolutionOptions::no_follow(),
            )
            .unwrap();
        let symlink_node = symlink_entry.node();

        // Verify it's a symbolic link
        assert!(symlink_node.is_symlink().unwrap());

        // Read the target
        let target = symlink_node.read_link().unwrap();
        assert_eq!(target, "target.txt");

        // Test that normal resolution follows the symlink
        let (target_entry, _) = vfs.resolve_path("/subdir/link_to_target.txt").unwrap();
        let target_node = target_entry.node();
        assert_eq!(target_node.file_type().unwrap(), FileType::RegularFile);
    }

    /// Test symlink metadata
    #[test_case]
    fn test_symlink_metadata() {
        use crate::fs::vfs_v2::manager::PathResolutionOptions;

        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        let target_path = "/some/long/target/path.txt".to_string();

        // Create symbolic link
        vfs.create_symlink("/symlink.txt", &target_path).unwrap();

        // Use no_follow to get the symlink itself
        let (symlink_entry, _) = vfs
            .resolve_path_with_options("/symlink.txt", &PathResolutionOptions::no_follow())
            .unwrap();
        let symlink_node = symlink_entry.node();
        let metadata = symlink_node.metadata().unwrap();

        // Check metadata properties
        assert!(matches!(metadata.file_type, FileType::SymbolicLink(_)));
        assert_eq!(metadata.size, target_path.len()); // Size should be target path length
        assert_eq!(metadata.link_count, 1);
        assert!(metadata.permissions.readable());
        assert_eq!(metadata.permissions.inode().unwrap().mode, 0o777);
    }

    /// Test symlink error conditions
    #[test_case]
    fn test_symlink_errors() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Test creating symlink with existing name
        vfs.create_file("/existing.txt", FileType::RegularFile)
            .unwrap();
        let result = vfs.create_symlink("/existing.txt", "/target.txt");
        assert!(result.is_err());
        if let Err(e) = result {
            assert!(matches!(e.kind, FileSystemErrorKind::AlreadyExists));
        }

        // Test creating symlink in non-directory (this should fail at path resolution level)
        vfs.create_file("/file.txt", FileType::RegularFile).unwrap();
        let result = vfs.create_symlink("/file.txt/symlink.txt", "/target.txt");
        assert!(result.is_err());
        // This will fail because "/file.txt" is not a directory, so we can't resolve "/file.txt/symlink.txt"
    }

    /// Test reading link from non-symlink returns error
    #[test_case]
    fn test_read_link_error() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create regular file
        vfs.create_file("/regular.txt", FileType::RegularFile)
            .unwrap();
        let (file_entry, _) = vfs.mount_tree.resolve_path("/regular.txt").unwrap();

        // Try to read link from regular file
        let result = file_entry.node().read_link();
        assert!(result.is_err());
        if let Err(e) = result {
            assert!(matches!(e.kind, FileSystemErrorKind::NotSupported));
        }

        // Create directory
        vfs.create_file("/dir", FileType::Directory).unwrap();
        let (dir_entry, _) = vfs.mount_tree.resolve_path("/dir").unwrap();

        // Try to read link from directory
        let result = dir_entry.node().read_link();
        assert!(result.is_err());
        if let Err(e) = result {
            assert!(matches!(e.kind, FileSystemErrorKind::NotSupported));
        }
    }

    /// Test symlink removal and memory cleanup
    #[test_case]
    fn test_symlink_removal() {
        use crate::fs::vfs_v2::manager::PathResolutionOptions;

        let tmpfs = TmpFS::new(1024); // Limited memory to test cleanup
        let vfs = VfsManager::new_with_root(tmpfs);

        let target_path = "/very/long/target/path/for/memory/test.txt".to_string();

        // Create symbolic link
        let create_result = vfs.create_symlink("/symlink.txt", &target_path);
        if let Err(ref e) = create_result {
            crate::println!("Debug: Create symlink failed with error: {:?}", e);
        }
        create_result.unwrap();

        // Verify symlink was created
        let symlink_result =
            vfs.resolve_path_with_options("/symlink.txt", &PathResolutionOptions::no_follow());
        if let Err(ref e) = symlink_result {
            crate::println!("Debug: Resolve symlink failed with error: {:?}", e);
            // Try to list root directory to see what's there
            match vfs.readdir("/") {
                Ok(entries) => {
                    crate::println!("Debug: Root directory contents:");
                    for entry in entries {
                        crate::println!("  - {}", entry.name);
                    }
                }
                Err(e) => crate::println!("Debug: Failed to read root directory: {:?}", e),
            }
        }
        assert!(
            symlink_result.is_ok(),
            "Symlink should exist after creation"
        );

        // Remove the symlink
        let remove_result = vfs.remove("/symlink.txt");
        if let Err(ref e) = remove_result {
            crate::println!("Debug: Remove failed with error: {:?}", e);
        }
        remove_result.unwrap();

        // Verify symlink is gone
        let result = vfs.resolve_path("/symlink.txt");
        assert!(result.is_err());
    }

    /// Test symlinks in subdirectories
    #[test_case]
    fn test_symlink_subdirectories() {
        use crate::fs::vfs_v2::manager::PathResolutionOptions;

        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create directory structure
        vfs.create_file("/dir1", FileType::Directory).unwrap();
        vfs.create_file("/dir2", FileType::Directory).unwrap();
        vfs.create_file("/dir1/target.txt", FileType::RegularFile)
            .unwrap();

        // Create symlink in different directory
        vfs.create_symlink("/dir2/link_to_target.txt", "/dir1/target.txt")
            .unwrap();

        // Use no_follow to get the symlink itself, not the target
        let (symlink_entry, _) = vfs
            .resolve_path_with_options(
                "/dir2/link_to_target.txt",
                &PathResolutionOptions::no_follow(),
            )
            .unwrap();
        let symlink_node = symlink_entry.node();

        // Verify it's a symlink and get target
        assert!(symlink_node.is_symlink().unwrap());
        let target = symlink_node.read_link().unwrap();
        assert_eq!(target, "/dir1/target.txt");
    }

    /// Test symlink creation directly in TmpFS (not through VFS)
    #[test_case]
    fn test_symlink_direct_tmpfs() {
        use crate::fs::vfs_v2::core::FileSystemOperations;

        let tmpfs = TmpFS::new(0);
        let root_node = tmpfs.root_node();

        // Create symbolic link directly through TmpFS
        let symlink_node = tmpfs
            .create(
                &root_node,
                &"symlink.txt".to_string(),
                FileType::SymbolicLink("/target.txt".to_string()),
                0o644,
            )
            .unwrap();

        // Debug output
        let metadata = symlink_node.metadata().unwrap();
        crate::println!("Debug: direct tmpfs symlink metadata: {:?}", metadata);
        let file_type = symlink_node.file_type().unwrap();
        crate::println!("Debug: direct tmpfs symlink file_type: {:?}", file_type);

        // Verify it's a symbolic link
        assert!(symlink_node.is_symlink().unwrap());
        assert!(matches!(
            symlink_node.file_type().unwrap(),
            FileType::SymbolicLink(_)
        ));

        // Read the target
        let target = symlink_node.read_link().unwrap();
        assert_eq!(target, "/target.txt");
    }

    /// Test removing files through symlink directories (ensuring intermediate symlinks are followed)
    #[test_case]
    fn test_remove_through_symlink_directory() {
        use crate::fs::vfs_v2::manager::PathResolutionOptions;

        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create directory structure: /real_dir/file.txt
        vfs.create_dir("/real_dir").unwrap();
        vfs.create_file("/real_dir/file.txt", FileType::RegularFile)
            .unwrap();

        // Create symlink to directory: /symlink_dir -> /real_dir
        vfs.create_symlink("/symlink_dir", "/real_dir").unwrap();

        // Verify we can access file through symlink directory
        let (file_through_symlink, _) = vfs.resolve_path("/symlink_dir/file.txt").unwrap();
        assert_eq!(
            file_through_symlink.node().file_type().unwrap(),
            FileType::RegularFile
        );

        // Remove file through symlink directory path
        // This should follow the intermediate symlink (/symlink_dir) but remove the actual file
        vfs.remove("/symlink_dir/file.txt").unwrap();

        // Verify file is removed from real directory
        let result = vfs.resolve_path("/real_dir/file.txt");
        assert!(
            result.is_err(),
            "File should be removed from real directory"
        );

        // Verify symlink directory still exists
        let (symlink_dir, _) = vfs
            .resolve_path_with_options("/symlink_dir", &PathResolutionOptions::no_follow())
            .unwrap();
        assert!(
            symlink_dir.node().is_symlink().unwrap(),
            "Symlink directory should still exist"
        );
    }

    /// Test removing a symlink when it's the final component of a path through symlink directories
    #[test_case]
    fn test_remove_symlink_through_symlink_directory() {
        use crate::fs::vfs_v2::manager::PathResolutionOptions;

        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create directory structure
        vfs.create_dir("/real_dir").unwrap();
        vfs.create_file("/real_dir/target.txt", FileType::RegularFile)
            .unwrap();

        // Create symlink to directory: /symlink_dir -> /real_dir
        vfs.create_symlink("/symlink_dir", "/real_dir").unwrap();

        // Create symlink inside the real directory: /real_dir/link_to_target -> target.txt
        vfs.create_symlink("/real_dir/link_to_target", "target.txt")
            .unwrap();

        // Verify we can access the symlink through symlink directory
        let (symlink_through_dir, _) = vfs
            .resolve_path_with_options(
                "/symlink_dir/link_to_target",
                &PathResolutionOptions::no_follow(),
            )
            .unwrap();
        assert!(symlink_through_dir.node().is_symlink().unwrap());

        // Remove the symlink through symlink directory path
        // This should follow /symlink_dir but remove the symlink /real_dir/link_to_target
        vfs.remove("/symlink_dir/link_to_target").unwrap();

        // Verify symlink is removed from real directory
        let result = vfs.resolve_path_with_options(
            "/real_dir/link_to_target",
            &PathResolutionOptions::no_follow(),
        );
        assert!(
            result.is_err(),
            "Symlink should be removed from real directory"
        );

        // Verify target file still exists
        let (target_file, _) = vfs.resolve_path("/real_dir/target.txt").unwrap();
        assert_eq!(
            target_file.node().file_type().unwrap(),
            FileType::RegularFile
        );

        // Verify symlink directory still exists
        let (symlink_dir, _) = vfs
            .resolve_path_with_options("/symlink_dir", &PathResolutionOptions::no_follow())
            .unwrap();
        assert!(symlink_dir.node().is_symlink().unwrap());
    }

    /// Test file creation through directory symlink
    #[test_case]
    fn test_file_creation_through_directory_symlink() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create directory structure
        vfs.create_dir("/real_dir").unwrap();

        // Create symlink to directory: /symlink_dir -> /real_dir
        vfs.create_symlink("/symlink_dir", "/real_dir").unwrap();

        // Create file through symlink directory
        vfs.create_file("/symlink_dir/new_file.txt", FileType::RegularFile)
            .unwrap();

        // Verify file exists in real directory
        let (file_in_real, _) = vfs.resolve_path("/real_dir/new_file.txt").unwrap();
        assert_eq!(
            file_in_real.node().file_type().unwrap(),
            FileType::RegularFile
        );

        // Verify file is accessible through symlink
        let (file_through_symlink, _) = vfs.resolve_path("/symlink_dir/new_file.txt").unwrap();
        assert_eq!(
            file_through_symlink.node().file_type().unwrap(),
            FileType::RegularFile
        );

        // Both paths should resolve to the same node
        assert_eq!(file_in_real.node().id(), file_through_symlink.node().id());
    }

    /// Test file open/read/write through directory symlink
    #[test_case]
    fn test_file_operations_through_directory_symlink() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create directory and file
        vfs.create_dir("/real_dir").unwrap();
        vfs.create_file("/real_dir/data.txt", FileType::RegularFile)
            .unwrap();

        // Create symlink to directory
        vfs.create_symlink("/symlink_dir", "/real_dir").unwrap();

        // Write data through symlink path
        let write_file = vfs.open("/symlink_dir/data.txt", 0x02).unwrap(); // Write mode
        if let crate::object::KernelObject::File(file_obj) = write_file {
            file_obj.write(b"Hello through symlink!").unwrap();
        }

        // Read data through real path
        let read_file = vfs
            .open("/real_dir/data.txt", scarlet_abi::fs::VFS_O_RDONLY)
            .unwrap(); // Read mode
        if let crate::object::KernelObject::File(file_obj) = read_file {
            let mut buffer = [0u8; 64];
            let bytes_read = file_obj.read(&mut buffer).unwrap();
            assert_eq!(&buffer[..bytes_read], b"Hello through symlink!");
        }

        // Read data through symlink path as well
        let read_symlink = vfs
            .open("/symlink_dir/data.txt", scarlet_abi::fs::VFS_O_RDONLY)
            .unwrap();
        if let crate::object::KernelObject::File(file_obj) = read_symlink {
            let mut buffer = [0u8; 64];
            let bytes_read = file_obj.read(&mut buffer).unwrap();
            assert_eq!(&buffer[..bytes_read], b"Hello through symlink!");
        }
    }

    /// Test file symlink removal (removing the symlink itself, not the target)
    #[test_case]
    fn test_file_symlink_removal() {
        use crate::fs::vfs_v2::manager::PathResolutionOptions;

        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create target file
        vfs.create_file("/target.txt", FileType::RegularFile)
            .unwrap();

        // Create symlink to file
        vfs.create_symlink("/file_symlink.txt", "/target.txt")
            .unwrap();

        // Verify symlink exists
        let (symlink, _) = vfs
            .resolve_path_with_options("/file_symlink.txt", &PathResolutionOptions::no_follow())
            .unwrap();
        assert!(symlink.node().is_symlink().unwrap());

        // Remove the symlink (not the target)
        vfs.remove("/file_symlink.txt").unwrap();

        // Verify symlink is gone
        let result =
            vfs.resolve_path_with_options("/file_symlink.txt", &PathResolutionOptions::no_follow());
        assert!(result.is_err(), "Symlink should be removed");

        // Verify target file still exists
        let (target, _) = vfs.resolve_path("/target.txt").unwrap();
        assert_eq!(target.node().file_type().unwrap(), FileType::RegularFile);
    }

    /// Test open/read/write operations through file symlink
    #[test_case]
    fn test_file_operations_through_file_symlink() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create target file
        vfs.create_file("/target.txt", FileType::RegularFile)
            .unwrap();

        // Create symlink to file
        vfs.create_symlink("/file_symlink.txt", "/target.txt")
            .unwrap();

        // Write data through symlink
        let write_file = vfs.open("/file_symlink.txt", 0x02).unwrap(); // Write mode
        if let crate::object::KernelObject::File(file_obj) = write_file {
            file_obj.write(b"Data via file symlink").unwrap();
        }

        // Read data through target file
        let read_target = vfs
            .open("/target.txt", scarlet_abi::fs::VFS_O_RDONLY)
            .unwrap(); // Read mode
        if let crate::object::KernelObject::File(file_obj) = read_target {
            let mut buffer = [0u8; 64];
            let bytes_read = file_obj.read(&mut buffer).unwrap();
            assert_eq!(&buffer[..bytes_read], b"Data via file symlink");
        }

        // Write more data through target file (truncate first to overwrite)
        let write_target = vfs.open("/target.txt", 0x02).unwrap(); // Write mode
        if let crate::object::KernelObject::File(file_obj) = write_target {
            file_obj.truncate(0).unwrap(); // Clear the file first
            file_obj.write(b"Additional data").unwrap();
        }

        // Read updated data through symlink
        let read_symlink = vfs
            .open("/file_symlink.txt", scarlet_abi::fs::VFS_O_RDONLY)
            .unwrap(); // Read mode
        if let crate::object::KernelObject::File(file_obj) = read_symlink {
            let mut buffer = [0u8; 64];
            let bytes_read = file_obj.read(&mut buffer).unwrap();
            assert_eq!(&buffer[..bytes_read], b"Additional data");
        }
    }

    /// Test nested directory symlinks for file operations
    #[test_case]
    fn test_nested_directory_symlink_operations() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create nested directory structure
        vfs.create_dir("/level1").unwrap();
        vfs.create_dir("/level1/level2").unwrap();
        vfs.create_file("/level1/level2/deep_file.txt", FileType::RegularFile)
            .unwrap();

        // Create symlinks at different levels
        vfs.create_symlink("/link_level1", "/level1").unwrap();
        vfs.create_symlink("/level1/link_level2", "level2").unwrap(); // Relative path

        // Access file through multiple symlinks: /link_level1/link_level2/deep_file.txt
        let (deep_file, _) = vfs
            .resolve_path("/link_level1/link_level2/deep_file.txt")
            .unwrap();
        assert_eq!(deep_file.node().file_type().unwrap(), FileType::RegularFile);

        // Write data through nested symlink path
        let write_file = vfs
            .open("/link_level1/link_level2/deep_file.txt", 0x02)
            .unwrap();
        if let crate::object::KernelObject::File(file_obj) = write_file {
            file_obj.write(b"Deep symlink data").unwrap();
        }

        // Read data through real path
        let read_file = vfs
            .open(
                "/level1/level2/deep_file.txt",
                scarlet_abi::fs::VFS_O_RDONLY,
            )
            .unwrap();
        if let crate::object::KernelObject::File(file_obj) = read_file {
            let mut buffer = [0u8; 64];
            let bytes_read = file_obj.read(&mut buffer).unwrap();
            assert_eq!(&buffer[..bytes_read], b"Deep symlink data");
        }

        // Create new file through nested symlink path
        vfs.create_file(
            "/link_level1/link_level2/new_deep_file.txt",
            FileType::RegularFile,
        )
        .unwrap();

        // Verify file exists in real location
        let (new_file, _) = vfs
            .resolve_path("/level1/level2/new_deep_file.txt")
            .unwrap();
        assert_eq!(new_file.node().file_type().unwrap(), FileType::RegularFile);
    }

    /// Test socket file creation and integration with VFS
    #[cfg(feature = "network")]
    #[test_case]
    fn test_socket_file_creation() {
        use crate::fs::SocketFileInfo;
        use crate::network::{NetworkManager, SocketProtocol, SocketType, local::LocalSocket};
        use alloc::sync::Arc;

        // Initialize network manager
        let network_manager = NetworkManager::init();

        // Create TmpFS and VFS manager
        let tmpfs = TmpFS::new(0); // Unlimited memory
        let vfs = VfsManager::new_with_root(tmpfs);

        // Create a local socket
        let socket = Arc::new(LocalSocket::new(
            SocketType::Stream,
            SocketProtocol::Default,
        ));

        // Register socket with network manager
        let socket_id = 1001; // Use a specific socket ID
        network_manager
            .register_socket_with_id(
                socket_id,
                socket.clone() as Arc<dyn crate::network::SocketObject>,
            )
            .unwrap();

        // Create socket file in VFS
        let socket_file_type = FileType::Socket(SocketFileInfo { socket_id });
        vfs.create_file("/my_socket.sock", socket_file_type)
            .unwrap();

        // Verify socket file exists and has correct type
        let (socket_entry, _) = vfs.resolve_path("/my_socket.sock").unwrap();
        let socket_node = socket_entry.node();

        match socket_node.file_type().unwrap() {
            FileType::Socket(info) => {
                assert_eq!(info.socket_id, socket_id);
            }
            other => panic!("Expected Socket file type, got {:?}", other),
        }

        // Open the socket file
        let socket_file = vfs.open("/my_socket.sock", 0x02).unwrap(); // Write mode

        // Verify it's a file object
        assert!(matches!(socket_file, crate::object::KernelObject::File(_)));

        crate::println!("[Test] Socket VFS integration test passed!");
    }

    // ===== RENAME / MOVE TESTS =====

    /// Rename a regular file within the same directory
    #[test_case]
    fn test_rename_file_same_dir() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        vfs.create_file("/hello.txt", FileType::RegularFile)
            .unwrap();
        vfs.rename("/hello.txt", "/world.txt").unwrap();

        // Old path must no longer exist
        assert!(vfs.resolve_path("/hello.txt").is_err());

        // New path must exist and be a regular file
        let meta = vfs.metadata("/world.txt").unwrap();
        assert_eq!(meta.file_type, FileType::RegularFile);
    }

    /// Move a file to a different directory
    #[test_case]
    fn test_rename_file_different_dir() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        vfs.create_dir("/src").unwrap();
        vfs.create_dir("/dst").unwrap();
        vfs.create_file("/src/file.txt", FileType::RegularFile)
            .unwrap();

        vfs.rename("/src/file.txt", "/dst/file.txt").unwrap();

        assert!(vfs.resolve_path("/src/file.txt").is_err());
        let meta = vfs.metadata("/dst/file.txt").unwrap();
        assert_eq!(meta.file_type, FileType::RegularFile);
    }

    /// Rename a directory
    #[test_case]
    fn test_rename_directory() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        vfs.create_dir("/olddir").unwrap();
        vfs.create_file("/olddir/child.txt", FileType::RegularFile)
            .unwrap();

        vfs.rename("/olddir", "/newdir").unwrap();

        assert!(vfs.resolve_path("/olddir").is_err());
        // The directory and its contents must be reachable via the new path
        let meta = vfs.metadata("/newdir").unwrap();
        assert_eq!(meta.file_type, FileType::Directory);
        let meta_child = vfs.metadata("/newdir/child.txt").unwrap();
        assert_eq!(meta_child.file_type, FileType::RegularFile);
    }

    /// Renaming to the same path is a no-op
    #[test_case]
    fn test_rename_same_path() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        vfs.create_file("/same.txt", FileType::RegularFile).unwrap();
        vfs.rename("/same.txt", "/same.txt").unwrap();

        let meta = vfs.metadata("/same.txt").unwrap();
        assert_eq!(meta.file_type, FileType::RegularFile);
    }

    /// Rename replaces an existing file at the destination
    #[test_case]
    fn test_rename_replaces_existing_file() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        vfs.create_file("/a.txt", FileType::RegularFile).unwrap();
        vfs.create_file("/b.txt", FileType::RegularFile).unwrap();

        vfs.rename("/a.txt", "/b.txt").unwrap();

        assert!(vfs.resolve_path("/a.txt").is_err());
        let meta = vfs.metadata("/b.txt").unwrap();
        assert_eq!(meta.file_type, FileType::RegularFile);
    }

    /// Rename fails when destination is a non-empty directory
    #[test_case]
    fn test_rename_fails_nonempty_dst_dir() {
        use crate::fs::FileSystemErrorKind;

        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        vfs.create_dir("/src_dir").unwrap();
        vfs.create_dir("/dst_dir").unwrap();
        vfs.create_file("/dst_dir/occupied.txt", FileType::RegularFile)
            .unwrap();

        let err = vfs.rename("/src_dir", "/dst_dir").unwrap_err();
        assert_eq!(err.kind, FileSystemErrorKind::DirectoryNotEmpty);
    }

    /// Rename fails when source does not exist
    #[test_case]
    fn test_rename_fails_source_not_found() {
        use crate::fs::FileSystemErrorKind;

        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        let err = vfs.rename("/nonexistent.txt", "/new.txt").unwrap_err();
        assert_eq!(err.kind, FileSystemErrorKind::NotFound);
    }

    /// Rename preserves file content
    #[test_case]
    fn test_rename_preserves_content() {
        let tmpfs = TmpFS::new(0);
        let vfs = VfsManager::new_with_root(tmpfs);

        vfs.create_file("/original.txt", FileType::RegularFile)
            .unwrap();

        // Write some content
        let file = vfs.open("/original.txt", 0x02).unwrap();
        if let crate::object::KernelObject::File(f) = file {
            f.write(b"rename test content").unwrap();
        }

        vfs.rename("/original.txt", "/renamed.txt").unwrap();

        // Read back via the new path
        let file = vfs
            .open("/renamed.txt", scarlet_abi::fs::VFS_O_RDONLY)
            .unwrap();
        if let crate::object::KernelObject::File(f) = file {
            let mut buf = [0u8; 64];
            let len = f.read(&mut buf).unwrap();
            assert_eq!(&buf[..len], b"rename test content");
        }
    }
}
