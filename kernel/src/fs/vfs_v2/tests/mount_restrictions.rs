use crate::fs::vfs_v2::{
    drivers::{overlayfs::OverlayFS, tmpfs::TmpFS},
    mount_tree::MountRestrictions as R,
};
use crate::fs::{DeviceFileInfo, FileSystemErrorKind, FileType, VfsManager};
use alloc::{string::ToString, sync::Arc, vec};

fn fixture() -> Arc<VfsManager> {
    let fs = Arc::new(VfsManager::new());
    fs.create_dir("/restricted").unwrap();
    fs.create_dir("/bind").unwrap();
    fs.mount(TmpFS::new(0), "/restricted", 14).unwrap();
    fs.create_file("/restricted/image", FileType::RegularFile)
        .unwrap();
    fs
}
fn assert_restricted(fs: &VfsManager, path: &str) {
    let object = fs.open(path, 0).unwrap();
    let file = object.as_file().unwrap();
    assert!(!file.allows_execution());
    assert!(!file.allows_execution_privilege_gain());
    assert_eq!(
        object
            .as_memory_mappable()
            .unwrap()
            .maximum_mapping_permissions()
            & 4,
        0
    );
}

#[test_case]
fn restrictions_survive_bind_rooted_view_namespace_copy_and_detached_handles() {
    let fs = fixture();
    fs.bind_mount("/restricted", "/bind").unwrap();
    assert_restricted(&fs, "/bind/image");
    let rooted = VfsManager::view_rooted_at(&fs, "/bind").unwrap();
    assert_restricted(&rooted, "/image");
    let copy = VfsManager::clone_mount_namespace_deep(&fs).unwrap();
    assert_restricted(&copy, "/restricted/image");
    let object = fs.open("/bind/image", 0).unwrap();
    fs.unmount("/bind").unwrap();
    assert!(!object.as_file().unwrap().allows_execution());
    assert_eq!(
        copy.resolve_path("/bind").unwrap().1.restrictions.bits(),
        14
    );
    let (entry, mount) = rooted.resolve_path("/").unwrap();
    assert!(
        !rooted
            .open_from(&entry, &mount, "image", 0)
            .unwrap()
            .as_file()
            .unwrap()
            .allows_execution()
    );
    assert!(
        !rooted
            .open_at(Some((&entry, &mount)), "image", 0, 0)
            .unwrap()
            .as_file()
            .unwrap()
            .allows_execution()
    );
}

#[test_case]
fn nodev_blocks_all_opens_before_driver_but_keeps_metadata() {
    let fs = fixture();
    for (name, device_type) in [
        ("char", crate::device::DeviceType::Char),
        ("block", crate::device::DeviceType::Block),
    ] {
        let path = alloc::format!("/restricted/{name}");
        fs.create_device_file(
            &path,
            DeviceFileInfo {
                device_id: usize::MAX,
                device_type,
            },
        )
        .unwrap();
        assert!(fs.resolve_path(&path).unwrap().0.node().metadata().is_ok());
        let (entry, mount) = fs.resolve_path("/restricted").unwrap();
        for result in [
            fs.open(&path, 0),
            fs.open_at(None, &path, 0, 0),
            fs.open_from(&entry, &mount, name, 0),
        ] {
            assert!(matches!(result, Err(e) if e.kind == FileSystemErrorKind::PermissionDenied));
        }
    }
}

#[test_case]
fn overlay_retains_actual_backing_mount_including_nested_restricted_mounts() {
    let fs = fixture();
    let overlay =
        OverlayFS::new_from_paths_and_vfs(None, vec![(&fs, "/")], "restricted-lower").unwrap();
    let view = VfsManager::new_with_root(overlay);
    assert_restricted(&view, "/restricted/image");
    fs.create_device_file(
        "/restricted/char",
        DeviceFileInfo {
            device_id: usize::MAX,
            device_type: crate::device::DeviceType::Char,
        },
    )
    .unwrap();
    assert!(
        matches!(view.open("/restricted/char", 0), Err(e) if e.kind == FileSystemErrorKind::PermissionDenied)
    );
}

#[test_case]
fn unsupported_mount_flags_do_not_replace_existing_mounts() {
    let fs = fixture();
    for flags in [0x10, 0x20, u32::MAX] {
        assert!(fs.mount(TmpFS::new(0), "/restricted", flags).is_err());
        assert_restricted(&fs, "/restricted/image");
    }
    assert_eq!(R::from_bits(14).unwrap().bits(), 14);
}

#[test_case]
fn a_view_rooted_at_an_open_directory_sees_that_directory_and_its_restrictions() {
    use crate::fs::vfs_v2::core::VfsFileObject;
    let source = fixture();
    source.create_dir("/restricted/rootfs").unwrap();
    source
        .create_file("/restricted/rootfs/image", FileType::RegularFile)
        .unwrap();
    let builder = Arc::new(VfsManager::new());
    let object = source.open("/restricted/rootfs", 0).unwrap();
    let file = object.as_file().unwrap();
    let file = file.as_any().downcast_ref::<VfsFileObject>().unwrap();
    let rooted = VfsManager::view_rooted_at_entry(
        &builder,
        file.get_vfs_entry().clone(),
        file.get_mount_point(),
        R::default(),
    )
    .unwrap();
    assert_restricted(&rooted, "/image");
    assert!(rooted.open("/../image", 0).is_ok());
    assert!(rooted.open("/restricted", 0).is_err());
    let regular = source.open("/restricted/image", 0).unwrap();
    let regular = regular.as_file().unwrap();
    let regular = regular.as_any().downcast_ref::<VfsFileObject>().unwrap();
    assert!(
        VfsManager::view_rooted_at_entry(
            &builder,
            regular.get_vfs_entry().clone(),
            regular.get_mount_point(),
            R::default(),
        )
        .is_err()
    );
}

fn read_only(result: Result<impl Sized, crate::fs::FileSystemError>) -> bool {
    matches!(result, Err(e) if e.kind == FileSystemErrorKind::ReadOnly)
}

#[test_case]
fn read_only_mounts_refuse_every_change_but_allow_reads_devices_and_mounts() {
    let fs = Arc::new(VfsManager::new());
    fs.create_dir("/ro").unwrap();
    let data = TmpFS::new(0);
    // Populate through a writable bind first, then look through a read-only one.
    fs.create_dir("/rw").unwrap();
    fs.mount(data, "/rw", 0).unwrap();
    fs.create_file("/rw/file", FileType::RegularFile).unwrap();
    fs.create_dir("/rw/dir").unwrap();
    fs.create_device_file(
        "/rw/null",
        DeviceFileInfo {
            device_id: usize::MAX,
            device_type: crate::device::DeviceType::Char,
        },
    )
    .unwrap();
    let rw = Arc::clone(&fs);
    fs.bind_mount_from_restricted(
        &rw,
        "/rw",
        "/ro",
        false,
        R::from_bits(R::READ_ONLY).unwrap(),
    )
    .unwrap();
    assert!(fs.open("/ro/file", 0).is_ok());
    assert!(read_only(fs.open("/ro/file", 1)));
    assert!(read_only(fs.open("/ro/file", 2)));
    assert!(read_only(fs.open_at(None, "/ro/file", 1, 0)));
    assert!(read_only(fs.open_at(None, "/ro/new", 0x41, 0o600)));
    assert!(read_only(fs.open("/ro/new", 0x41 | 0x80)));
    let (entry, mount) = fs.resolve_path("/ro").unwrap();
    assert!(read_only(fs.open_from(&entry, &mount, "file", 2)));
    assert!(read_only(
        fs.create_file("/ro/other", FileType::RegularFile)
    ));
    assert!(read_only(fs.create_dir("/ro/sub")));
    assert!(read_only(fs.create_symlink("/ro/link", "file")));
    assert!(read_only(fs.remove("/ro/file")));
    assert!(read_only(fs.rename("/ro/file", "/ro/moved")));
    assert!(read_only(fs.create_hardlink("/ro/file", "/ro/alias")));
    assert!(read_only(fs.chmod("/ro/file", 0o600)));
    let object = fs.open("/ro/file", 0).unwrap();
    assert!(
        object
            .as_file()
            .unwrap()
            .set_times(crate::fs::FileTimeUpdate {
                accessed: Some(1),
                modified: None,
            })
            .is_err()
    );
    // The same files stay writable through the writable mount.
    assert!(fs.open("/rw/file", 2).is_ok());
    assert!(fs.chmod("/rw/file", 0o600).is_ok());
    // Mount points beneath a read-only mount still take mounts.
    fs.mount(TmpFS::new(0), "/ro/dir", 0).unwrap();
    fs.create_file("/ro/dir/scratch", FileType::RegularFile)
        .unwrap();
    // Device nodes name endpoints stored elsewhere: opening one for writing
    // does not change the read-only filesystem.
    assert!(!read_only(fs.open("/ro/null", 2)));
}

#[test_case]
fn restricted_binds_and_rooted_views_only_add_restrictions() {
    let fs = fixture();
    fs.create_dir("/restricted/inner").unwrap();
    fs.mount(TmpFS::new(0), "/restricted/inner", 0).unwrap();
    fs.create_file("/restricted/inner/file", FileType::RegularFile)
        .unwrap();
    fs.create_dir("/copy").unwrap();
    let source = Arc::clone(&fs);
    fs.bind_mount_from_restricted(
        &source,
        "/restricted",
        "/copy",
        true,
        R::from_bits(R::READ_ONLY).unwrap(),
    )
    .unwrap();
    // The source's restrictions stay, and the submount is read-only too.
    assert_restricted(&fs, "/copy/image");
    assert!(read_only(fs.open("/copy/image", 2)));
    assert!(read_only(fs.open("/copy/inner/file", 2)));
    assert!(fs.open("/restricted/inner/file", 2).is_ok());

    use crate::fs::vfs_v2::core::VfsFileObject;
    let object = fs.open("/restricted", 0).unwrap();
    let file = object.as_file().unwrap();
    let file = file.as_any().downcast_ref::<VfsFileObject>().unwrap();
    let rooted = VfsManager::view_rooted_at_entry(
        &fs,
        file.get_vfs_entry().clone(),
        file.get_mount_point(),
        R::from_bits(R::READ_ONLY).unwrap(),
    )
    .unwrap();
    assert_restricted(&rooted, "/image");
    assert!(read_only(rooted.open("/image", 2)));
    assert!(read_only(rooted.create_dir("/new")));
    assert!(fs.create_dir("/restricted/new").is_ok());
}
