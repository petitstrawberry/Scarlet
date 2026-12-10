/// Simplified VFS v2 tests
///
/// These are basic tests to verify that VFS v2 components compile and work correctly.
pub mod advanced_tests;
pub mod cross_vfs_tests;
pub mod open_at_tests;
pub mod performance_tests;
pub mod remove_tests;
pub mod rename_status_tests;
pub mod symlink_cross_fs_test;

use crate::fs::vfs_v2::{
    core::*,
    drivers::tmpfs::TmpFS,
    manager::VfsManager,
    mount_tree::{MountOptionsV2, MountPoint, MountTree, MountType},
};
use alloc::{string::ToString, sync::Arc};

#[test_case]
fn test_nested_cwd_retains_ancestors_and_releases_them() {
    let vfs = VfsManager::new();
    vfs.create_dir("/usr").unwrap();
    vfs.create_dir("/usr/share").unwrap();
    vfs.create_dir("/usr/share/icons").unwrap();
    vfs.set_cwd_by_path("/usr").unwrap();
    vfs.set_cwd_by_path("share").unwrap();
    vfs.set_cwd_by_path("icons").unwrap();

    assert_eq!(vfs.get_cwd_path(), "/usr/share/icons");
    // Anchoring deliberately preserves components until the VFS walker checks
    // symlinks and directory requirements. Canonicalization resolves them.
    assert_eq!(vfs.resolve_path_to_absolute("."), "/usr/share/icons/.");
    assert_eq!(vfs.resolve_path_to_absolute("../"), "/usr/share/icons/../");
    assert_eq!(vfs.canonicalize(".").unwrap(), "/usr/share/icons");
    assert_eq!(vfs.canonicalize("../").unwrap(), "/usr/share");
    assert!(vfs.open(".", 0).is_ok());

    let (icons, _) = vfs.get_cwd().unwrap();
    let share = icons.parent().unwrap();
    let usr = share.parent().unwrap();
    let weak_icons = Arc::downgrade(&icons);
    let weak_share = Arc::downgrade(&share);
    let weak_usr = Arc::downgrade(&usr);
    let (resolved_parent, _) = vfs.resolve_path("..").unwrap();
    assert!(Arc::ptr_eq(&resolved_parent, &share));
    drop((icons, share, usr, resolved_parent));

    vfs.set_cwd_by_path("..").unwrap();
    assert_eq!(vfs.get_cwd_path(), "/usr/share");
    assert!(weak_icons.upgrade().is_none());
    assert!(weak_share.upgrade().is_some());
    assert!(weak_usr.upgrade().is_some());

    vfs.set_cwd_by_path("/").unwrap();
    assert!(weak_share.upgrade().is_none());
    assert!(weak_usr.upgrade().is_none());
}

#[test_case]
fn test_rename_relocates_cwd_and_open_directory_entries() {
    let vfs = VfsManager::new();
    for path in ["/from", "/from/child", "/to"] {
        vfs.create_dir(path).unwrap();
    }
    let (directory, mount) = vfs.resolve_path("/from").unwrap();
    vfs.set_cwd_by_path("/from/child").unwrap();
    vfs.rename("/from", "/to/moved").unwrap();
    assert_eq!(vfs.get_cwd_path(), "/to/moved/child");
    assert_eq!(vfs.canonicalize("..").unwrap(), "/to/moved");
    assert!(Arc::ptr_eq(
        &vfs.resolve_path("/to/moved").unwrap().0,
        &directory
    ));
    let (child, _) = vfs.resolve_path_from(&directory, &mount, "child").unwrap();
    assert!(Arc::ptr_eq(&child, &vfs.get_cwd().unwrap().0));
    vfs.rename("/to/moved", "/to/moved").unwrap();
    assert_eq!(vfs.get_cwd_path(), "/to/moved/child");
    vfs.rename("/to/moved/", "/to/renamed/").unwrap();
    assert_eq!(vfs.get_cwd_path(), "/to/renamed/child");
}

#[test_case]
fn test_rename_rejects_paths_that_would_corrupt_retained_entries() {
    let vfs = VfsManager::new();
    vfs.create_dir("/dir").unwrap();
    vfs.create_dir("/dir/child").unwrap();
    vfs.create_file("/file", crate::fs::FileType::RegularFile)
        .unwrap();
    vfs.create_symlink("/alias", "/dir").unwrap();
    vfs.set_cwd_by_path("/dir/child").unwrap();
    for (old, new) in [
        ("/alias/", "/moved"),
        ("/dir", ""),
        ("/file", "/missing/"),
        ("/dir", "/dir/child/cycle"),
        ("/dir", "/alias/"),
        ("/dir/.", "/moved"),
    ] {
        assert!(vfs.rename(old, new).is_err(), "rename {old} -> {new}");
        assert_eq!(vfs.get_cwd_path(), "/dir/child");
        assert_eq!(vfs.canonicalize("/alias/child").unwrap(), "/dir/child");
    }
}

#[test_case]
fn test_rename_mount_ancestor_preserves_namespace_path() {
    let vfs = VfsManager::new();
    vfs.create_dir("/parent").unwrap();
    vfs.create_dir("/parent/mount").unwrap();
    vfs.mount(TmpFS::new(1024 * 1024), "/parent/mount", 0)
        .unwrap();
    vfs.create_dir("/parent/mount/child").unwrap();
    vfs.set_cwd_by_path("/parent/mount/child").unwrap();
    vfs.rename("/parent", "/moved").unwrap();
    assert_eq!(vfs.get_cwd_path(), "/moved/mount/child");
    assert_eq!(vfs.canonicalize("../..").unwrap(), "/moved");
    assert!(vfs.rename("/moved/mount", "/other").is_err());
    assert_eq!(vfs.get_cwd_path(), "/moved/mount/child");
}

#[test_case]
fn test_rename_no_replace_preserves_existing_entries() {
    use crate::fs::{FileSystemErrorKind, FileType};

    let vfs = VfsManager::new();
    vfs.create_file("/source", FileType::RegularFile).unwrap();
    vfs.create_file("/target", FileType::RegularFile).unwrap();
    let source_id = vfs.metadata("/source").unwrap().file_id;
    let target_id = vfs.metadata("/target").unwrap().file_id;
    assert_eq!(
        vfs.rename_with_no_replace("/source", "/target", true)
            .unwrap_err()
            .kind,
        FileSystemErrorKind::AlreadyExists
    );
    assert_eq!(vfs.metadata("/source").unwrap().file_id, source_id);
    assert_eq!(vfs.metadata("/target").unwrap().file_id, target_id);

    vfs.create_symlink("/dangling", "/missing").unwrap();
    assert_eq!(
        vfs.rename_with_no_replace("/source", "/dangling", true)
            .unwrap_err()
            .kind,
        FileSystemErrorKind::AlreadyExists
    );
    vfs.rename_with_no_replace("/source", "/new", true).unwrap();
    assert!(vfs.metadata("/source").is_err());
    assert_eq!(vfs.metadata("/new").unwrap().file_id, source_id);
}

#[test_case]
fn test_symlink_metadata_does_not_follow_the_final_link() {
    use crate::fs::{FileSystemErrorKind, FileType};

    let vfs = VfsManager::new();
    vfs.create_dir("/dir").unwrap();
    vfs.create_file("/dir/file", FileType::RegularFile).unwrap();
    vfs.create_symlink("/dir/link", "file").unwrap();
    vfs.create_symlink("/dir/dangling", "missing").unwrap();
    vfs.create_symlink("/alias", "/dir").unwrap();

    let file_id = vfs.metadata("/dir/file").unwrap().file_id;
    assert_eq!(vfs.metadata("/alias/link").unwrap().file_id, file_id);
    let link = vfs.symlink_metadata("/alias/link").unwrap();
    assert_ne!(link.file_id, file_id);
    assert!(matches!(link.file_type, FileType::SymbolicLink(_)));
    let dangling = vfs.symlink_metadata("/alias/dangling").unwrap();
    assert!(matches!(dangling.file_type, FileType::SymbolicLink(_)));
    assert_eq!(
        vfs.metadata("/alias/dangling").unwrap_err().kind,
        FileSystemErrorKind::NotFound
    );

    vfs.set_cwd_by_path("/dir").unwrap();
    assert_eq!(vfs.symlink_metadata("link").unwrap().file_id, link.file_id);
    assert_eq!(vfs.symlink_metadata("file").unwrap().file_id, file_id);
    assert_eq!(
        vfs.symlink_metadata("missing").unwrap_err().kind,
        FileSystemErrorKind::NotFound
    );
}

/// Test basic mount tree operations
#[test_case]
fn test_mount_tree_basic() {
    // Create root TmpFS
    let root_tmpfs = TmpFS::new(1024 * 1024);
    let root_node = root_tmpfs.root_node();
    let root_entry = VfsEntry::new(None, "/".to_string(), root_node);

    // Create mount tree
    let mount_tree = MountTree::new(root_entry.clone(), root_tmpfs.clone());

    // Test basic functionality
    assert_eq!(mount_tree.root_mount.read().root.name(), "/");
    // For now, just verify that the mount tree was created successfully
}

/// Test mount point creation
#[test_case]
fn test_mount_point_creation() {
    // Create TmpFS
    let tmpfs = TmpFS::new(1024 * 1024);
    let root_node = tmpfs.root_node();
    let entry = VfsEntry::new(None, "/".to_string(), root_node);

    // Create mount point
    let mount_point = MountPoint::new_regular("/mnt".to_string(), entry.clone(), tmpfs.clone());

    // Test properties
    assert_eq!(*mount_point.path.read(), "/mnt");
    assert!(matches!(mount_point.mount_type, MountType::Regular));
}

/// Test VfsManager creation
#[test_case]
fn test_vfs_manager_creation() {
    let manager = VfsManager::new();

    // Test that manager is created successfully
    // Just verify it can be created without panicking
    let _manager_arc = Arc::new(manager);
}

/// Unlinking a socket's name stops pathname lookups but leaves the socket
/// bound to its inode, so a new socket can bind the same pathname.
#[cfg(feature = "network")]
#[test_case]
fn test_remove_socket_file_keeps_socket_bound_to_its_inode() {
    use crate::network::local::LocalSocket;
    use crate::network::{NetworkManager, SocketError, SocketObject, SocketProtocol, SocketType};

    let vfs = VfsManager::new();
    let path = "/vfs-remove-named-socket-test";
    let first: Arc<dyn SocketObject> = Arc::new(LocalSocket::new(
        SocketType::Stream,
        SocketProtocol::Default,
    ));
    let second: Arc<dyn SocketObject> = Arc::new(LocalSocket::new(
        SocketType::Stream,
        SocketProtocol::Default,
    ));

    let network = NetworkManager::get_manager();
    network.bind_socket_path(&vfs, path, &first, false).unwrap();

    vfs.remove(path).unwrap();
    assert!(matches!(
        network.lookup_socket_path(&vfs, path),
        Err(SocketError::ConnectionRefused)
    ));

    network
        .bind_socket_path(&vfs, path, &second, false)
        .unwrap();
    // Releasing the unlinked socket must not touch the new inode's binding.
    network.unbind_socket_path(first.as_ref());
    assert!(Arc::ptr_eq(
        &network.lookup_socket_path(&vfs, path).unwrap(),
        &second
    ));
    network.unbind_socket_path(second.as_ref());
}

/// Test mount options
#[test_case]
fn test_mount_options() {
    let options = MountOptionsV2 {
        readonly: true,
        flags: 0,
    };

    let default_options = MountOptionsV2::default();

    assert!(options.readonly);
    assert!(!default_options.readonly);
}

pub mod mount_restrictions;

pub mod propagation;
