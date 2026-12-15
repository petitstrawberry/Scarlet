//! OverlayFS v2 tests including cross-VFS support

use super::super::tmpfs::TmpFS;
use super::{InodeAccess, OverlayFS};
use crate::fs::FileSystemErrorKind;
use crate::fs::FileSystemOperations;
use crate::fs::FileType;
use crate::fs::SeekFrom;
use crate::fs::VfsEntry;
use crate::fs::mount_tree::MountPoint;
use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

// Helper to create a MountPoint
fn make_mount(fs: Arc<dyn FileSystemOperations>) -> Arc<MountPoint> {
    let root_node = fs.root_node();
    let root_entry = VfsEntry::new(None, "/".to_string(), root_node);
    MountPoint::new_regular("/".to_string(), root_entry, fs)
}

fn make_mount_and_entry(fs: Arc<dyn FileSystemOperations>) -> (Arc<MountPoint>, Arc<VfsEntry>) {
    let root_node = fs.root_node();
    let root_entry = VfsEntry::new(None, "/".to_string(), root_node);
    let mp = MountPoint::new_regular("/".to_string(), root_entry.clone(), fs);
    (mp, root_entry)
}

fn rename_fixture() -> (Arc<TmpFS>, Arc<TmpFS>, Arc<OverlayFS>) {
    let upper = TmpFS::new(0);
    let lower = TmpFS::new(0);
    let overlay = OverlayFS::new(
        Some(make_mount_and_entry(upper.clone())),
        vec![make_mount_and_entry(lower.clone())],
        "rename".to_string(),
    )
    .unwrap();
    (upper, lower, overlay)
}

fn rename_file(
    fs: &dyn FileSystemOperations,
    parent: &Arc<dyn crate::fs::VfsNode>,
    name: &str,
    bytes: &[u8],
) -> Arc<dyn crate::fs::VfsNode> {
    let node = fs
        .create(parent, &name.to_string(), FileType::RegularFile, 0o644)
        .unwrap();
    assert_eq!(
        fs.open(&node, 2).unwrap().write(bytes).unwrap(),
        bytes.len()
    );
    node
}

fn rename_contents(fs: &dyn FileSystemOperations, node: &Arc<dyn crate::fs::VfsNode>) -> Vec<u8> {
    let file = fs.open(node, 0).unwrap();
    let mut bytes = vec![0; node.metadata().unwrap().size];
    assert_eq!(file.read(&mut bytes).unwrap(), bytes.len());
    bytes
}

#[test_case]
fn test_overlay_create_rejects_lower_collisions_without_copying_parents() {
    let (upper, lower, overlay) = rename_fixture();
    let parent = lower
        .create(
            &lower.root_node(),
            &"home".into(),
            FileType::Directory,
            0o755,
        )
        .unwrap();
    let directory = lower
        .create(&parent, &"extracted".into(), FileType::Directory, 0o755)
        .unwrap();
    let marker = rename_file(lower.as_ref(), &directory, "keep.txt", b"keep me");
    let file = rename_file(lower.as_ref(), &parent, "existing.txt", b"original");
    let home = overlay
        .lookup(&overlay.root_node(), &"home".into())
        .unwrap();
    for name in ["extracted", "existing.txt"] {
        for kind in [FileType::Directory, FileType::RegularFile] {
            let result = overlay.create(&home, &name.into(), kind, 0o755);
            assert!(matches!(result, Err(e) if e.kind == FileSystemErrorKind::AlreadyExists));
            assert!(upper.readdir(&upper.root_node()).unwrap().is_empty());
        }
    }
    assert_eq!(rename_contents(lower.as_ref(), &marker), b"keep me");
    assert_eq!(rename_contents(lower.as_ref(), &file), b"original");
    // A genuinely new sibling can still create the required upper parents.
    overlay
        .create(&home, &"new".into(), FileType::Directory, 0o755)
        .unwrap();
    assert!(matches!(
        overlay.create(&home, &"new".into(), FileType::Directory, 0o755),
        Err(e) if e.kind == FileSystemErrorKind::AlreadyExists
    ));
}

#[test_case]
fn test_overlay_create_allows_whiteouted_lower_file() {
    let (_, lower, overlay) = rename_fixture();
    let original = rename_file(lower.as_ref(), &lower.root_node(), "hidden", b"original");
    let root = overlay.root_node();
    overlay.remove(&root, &"hidden".into()).unwrap();
    assert!(overlay.lookup(&root, &"hidden".into()).is_err());
    let replacement = rename_file(overlay.as_ref(), &root, "hidden", b"new");
    assert_eq!(rename_contents(overlay.as_ref(), &replacement), b"new");
    assert_eq!(rename_contents(lower.as_ref(), &original), b"original");
}

#[test_case]
fn test_overlay_rename_retains_source_destination_nodes_and_open_files() {
    let (_, _, overlay) = rename_fixture();
    let root = overlay.root_node();
    let source = rename_file(overlay.as_ref(), &root, "stage", b"replacement");
    let source_again = overlay.lookup(&root, &"stage".to_string()).unwrap();
    let old = rename_file(overlay.as_ref(), &root, "document", b"original");
    let source_file = overlay.open(&source, 0).unwrap();
    let old_file = overlay.open(&old, 2).unwrap();
    overlay
        .rename(&root, &"stage".to_string(), &root, &"document".to_string())
        .unwrap();
    for _ in 0..3 {
        let current = overlay.lookup(&root, &"document".to_string()).unwrap();
        assert_eq!(current.id(), source.id());
        assert_eq!(current.metadata().unwrap().file_id, source.id());
        assert_eq!(rename_contents(overlay.as_ref(), &current), b"replacement");
        assert_eq!(
            rename_contents(overlay.as_ref(), &source_again),
            b"replacement"
        );
        assert_eq!(old.metadata().unwrap().file_id, old.id());
        assert_eq!(rename_contents(overlay.as_ref(), &old), b"original");
    }
    let mut source_bytes = [0; 11];
    assert_eq!(source_file.read(&mut source_bytes).unwrap(), 11);
    assert_eq!(&source_bytes, b"replacement");
    assert_eq!(old_file.write(b"detached").unwrap(), 8);
    assert_eq!(rename_contents(overlay.as_ref(), &old), b"detached");
    assert_eq!(rename_contents(overlay.as_ref(), &source), b"replacement");
    let recreated = rename_file(overlay.as_ref(), &root, "stage", b"new-stage");
    assert_ne!(recreated.id(), source.id());
    overlay
        .rename(&root, &"document".to_string(), &root, &"moved".to_string())
        .unwrap();
    assert_eq!(
        rename_contents(overlay.as_ref(), &source_again),
        b"replacement"
    );
    assert_eq!(
        overlay.lookup(&root, &"moved".to_string()).unwrap().id(),
        source.id()
    );
    assert!(overlay.lookup(&root, &"document".to_string()).is_err());
    let entries = overlay.readdir(&root).unwrap();
    assert_eq!(
        entries.iter().find(|e| e.name == "moved").unwrap().file_id,
        source.id()
    );
    // No global retired-inode table: only live paths remain registered.
    assert_eq!(overlay.inode_ids.read().by_path.len(), 2);
}

#[test_case]
fn test_overlay_rename_staging_replaces_lower_file_and_supports_second_save() {
    let (upper, lower, overlay) = rename_fixture();
    let lower_home = lower
        .create(
            &lower.root_node(),
            &"home".to_string(),
            FileType::Directory,
            0o755,
        )
        .unwrap();
    let original = rename_file(lower.as_ref(), &lower_home, "document", b"lower-original");
    let root = overlay.root_node();
    let home = overlay.lookup(&root, &"home".to_string()).unwrap();
    let retained_lower = overlay.lookup(&home, &"document".to_string()).unwrap();
    let lower_file = overlay.open(&retained_lower, 0).unwrap();
    // Creating an adjacent stage copies up its parent directory only.
    let first = rename_file(overlay.as_ref(), &home, "stage1", b"first");
    overlay
        .rename(&home, &"stage1".to_string(), &home, &"document".to_string())
        .unwrap();
    let second = rename_file(overlay.as_ref(), &home, "stage2", b"second");
    overlay
        .rename(&home, &"stage2".to_string(), &home, &"document".to_string())
        .unwrap();
    let current = overlay.lookup(&home, &"document".to_string()).unwrap();
    assert_eq!(current.id(), second.id());
    assert_eq!(rename_contents(overlay.as_ref(), &current), b"second");
    assert_eq!(rename_contents(overlay.as_ref(), &first), b"first");
    assert_eq!(
        rename_contents(overlay.as_ref(), &retained_lower),
        b"lower-original"
    );
    assert!(overlay.open(&retained_lower, 2).is_err());
    assert_eq!(
        rename_contents(lower.as_ref(), &original),
        b"lower-original"
    );
    let mut bytes = [0; 14];
    assert_eq!(lower_file.read(&mut bytes).unwrap(), 14);
    assert_eq!(&bytes, b"lower-original");
    let upper_home = upper
        .lookup(&upper.root_node(), &"home".to_string())
        .unwrap();
    assert!(
        upper
            .lookup(&upper_home, &".wh.document".to_string())
            .is_err()
    );
}

#[test_case]
fn test_overlay_rename_vfs_cache_no_replace_and_same_path() {
    use crate::fs::{FileSystemErrorKind, VfsManager};
    let (_, _, overlay) = rename_fixture();
    let vfs = VfsManager::new_with_root(overlay.clone());
    let root = overlay.root_node();
    let source = rename_file(overlay.as_ref(), &root, "stage", b"saved");
    rename_file(overlay.as_ref(), &root, "document", b"before");
    // Populate both entry caches before replacement.
    let retained = vfs.open("/stage", 0).unwrap();
    let original = vfs.open("/document", 0).unwrap();
    assert_eq!(
        vfs.rename_with_no_replace("/stage", "/document", true)
            .unwrap_err()
            .kind,
        FileSystemErrorKind::AlreadyExists
    );
    vfs.rename("/stage", "/stage").unwrap();
    vfs.rename("/stage", "/document").unwrap();
    for _ in 0..3 {
        let file = vfs.open("/document", 0).unwrap();
        assert_eq!(
            file.as_file().unwrap().metadata().unwrap().file_id,
            source.id()
        );
        let mut bytes = [0; 5];
        assert_eq!(file.as_file().unwrap().read(&mut bytes).unwrap(), 5);
        assert_eq!(&bytes, b"saved");
    }
    assert_eq!(
        retained.as_file().unwrap().metadata().unwrap().file_id,
        source.id()
    );
    let mut old = [0; 6];
    assert_eq!(original.as_file().unwrap().read(&mut old).unwrap(), 6);
    assert_eq!(&old, b"before");
    assert!(vfs.open("/stage", 0).is_err());
}

#[test_case]
fn test_overlay_rename_upper_failure_preserves_names_ids_and_retained_nodes() {
    use crate::fs::{FileSystemError, FileSystemErrorKind};
    let (_, _, overlay) = rename_fixture();
    let root = overlay.root_node();
    let source = rename_file(overlay.as_ref(), &root, "stage", b"new");
    let dest = rename_file(overlay.as_ref(), &root, "document", b"old");
    let error = overlay
        .rename_upper_regular(
            &root,
            &"stage".to_string(),
            &root,
            &"document".to_string(),
            |_, _, _, _| {
                Err(FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "injected backing rename failure",
                ))
            },
        )
        .unwrap_err();
    assert_eq!(error.kind, FileSystemErrorKind::NotSupported);
    assert_eq!(
        overlay.lookup(&root, &"stage".to_string()).unwrap().id(),
        source.id()
    );
    assert_eq!(
        overlay.lookup(&root, &"document".to_string()).unwrap().id(),
        dest.id()
    );
    assert_eq!(rename_contents(overlay.as_ref(), &source), b"new");
    assert_eq!(rename_contents(overlay.as_ref(), &dest), b"old");
    for node in [&source, &dest] {
        assert!(
            node.as_any()
                .downcast_ref::<super::OverlayNode>()
                .unwrap()
                .inode
                .backing
                .read()
                .is_none()
        );
    }
}

#[test_case]
fn test_overlay_rename_publication_excludes_readers_and_releases_on_error() {
    use crate::fs::{FileSystemError, FileSystemErrorKind};
    let (_, _, overlay) = rename_fixture();
    let root = overlay.root_node();
    let source = rename_file(overlay.as_ref(), &root, "stage", b"new");
    let directory_file = overlay.open(&root, 0).unwrap();
    let result = overlay.rename_upper_regular(&root, &"stage".to_string(), &root, &"new".to_string(),
        |_, _, _, _| {
            let _preempt = crate::sync::PreemptGuard::new();
            assert!(matches!(overlay.lookup(&root, &"stage".to_string()), Err(e) if e.kind == FileSystemErrorKind::Busy));
            assert!(matches!(overlay.open(&source, 0), Err(e) if e.kind == FileSystemErrorKind::Busy));
            assert_eq!(source.metadata().unwrap_err().kind, FileSystemErrorKind::Busy);
            assert_eq!(overlay.readdir(&root).unwrap_err().kind, FileSystemErrorKind::Busy);
            assert!(directory_file.metadata().is_err());
            assert!(directory_file.read(&mut [0; 256]).is_err());
            Err(FileSystemError::new(FileSystemErrorKind::NotSupported, "injected failure"))
        });
    assert!(result.is_err());
    assert_eq!(rename_contents(overlay.as_ref(), &source), b"new");
    assert!(overlay.lookup(&root, &"new".to_string()).is_err());
}

#[test_case]
fn test_overlay_rename_rejects_unsupported_cases_without_namespace_changes() {
    let (upper, lower, overlay) = rename_fixture();
    let root = overlay.root_node();
    let upper_root = upper.root_node();
    let lower_root = lower.root_node();
    let stage = rename_file(overlay.as_ref(), &root, "stage", b"stage");
    rename_file(lower.as_ref(), &lower_root, "lower", b"lower");
    rename_file(lower.as_ref(), &lower_root, "override", b"lower-override");
    rename_file(upper.as_ref(), &upper_root, "override", b"upper-override");
    rename_file(upper.as_ref(), &upper_root, ".wh.hidden", b"");
    rename_file(upper.as_ref(), &upper_root, ".wh.masked", b"");
    rename_file(upper.as_ref(), &upper_root, "masked", b"masked");
    overlay
        .create(&root, &"dir".to_string(), FileType::Directory, 0o755)
        .unwrap();
    overlay
        .create(
            &root,
            &"link".to_string(),
            FileType::SymbolicLink("stage".to_string()),
            0o777,
        )
        .unwrap();
    let below = lower
        .create(
            &lower_root,
            &"below".to_string(),
            FileType::Directory,
            0o755,
        )
        .unwrap();
    rename_file(lower.as_ref(), &below, "only", b"below");
    for (from, to) in [
        ("lower", "new"),
        ("override", "new"),
        ("dir", "new"),
        ("stage", "dir"),
        ("stage", "hidden"),
        ("masked", "new"),
        ("stage", ".wh.marker"),
        ("missing", "new"),
    ] {
        assert!(
            overlay
                .rename(&root, &from.to_string(), &root, &to.to_string())
                .is_err(),
            "{from} -> {to}"
        );
    }
    let dir = overlay.lookup(&root, &"dir".to_string()).unwrap();
    assert!(
        overlay
            .rename(&root, &"stage".to_string(), &dir, &"new".to_string())
            .is_err()
    );
    let below = overlay.lookup(&root, &"below".to_string()).unwrap();
    assert!(
        overlay
            .rename(&below, &"only".to_string(), &below, &"new".to_string())
            .is_err()
    );
    assert_eq!(rename_contents(overlay.as_ref(), &stage), b"stage");
    assert_eq!(
        overlay.lookup(&root, &"stage".to_string()).unwrap().id(),
        stage.id()
    );
    assert!(upper.lookup(&upper_root, &"below".to_string()).is_err());
    assert!(upper.lookup(&upper_root, &"new".to_string()).is_err());
    assert!(upper.lookup(&upper_root, &".wh.hidden".to_string()).is_ok());
    assert!(upper.lookup(&upper_root, &".wh.masked".to_string()).is_ok());
}

#[test_case]
fn test_vfs_exclusive_create_checks_lower_layer_before_creating_upper() {
    use crate::fs::{FileSystemErrorKind, VfsManager};

    const CREATE_NEW: u32 = 0x2 | 0x40 | 0x80;
    let lower = TmpFS::new(0);
    let upper = TmpFS::new(0);
    let lower_root = lower.root_node();
    let upper_root = upper.root_node();
    for (name, file_type) in [
        ("existing", FileType::RegularFile),
        ("dir", FileType::Directory),
        ("dangling", FileType::SymbolicLink("/missing".to_string())),
    ] {
        lower
            .create(&lower_root, &name.to_string(), file_type, 0o644)
            .unwrap();
    }
    let overlay = OverlayFS::new(
        Some(make_mount_and_entry(upper.clone())),
        vec![make_mount_and_entry(lower.clone())],
        "exclusive-create".to_string(),
    )
    .unwrap();
    let vfs = VfsManager::new_with_root(overlay);

    for name in ["existing", "dir", "dangling"] {
        let path = alloc::format!("/{name}");
        assert!(matches!(
            vfs.open(&path, CREATE_NEW | 0x200),
            Err(error) if error.kind == FileSystemErrorKind::AlreadyExists
        ));
        assert!(matches!(
            upper.lookup(&upper_root, &name.to_string()),
            Err(error) if error.kind == FileSystemErrorKind::NotFound
        ));
    }

    let handle = vfs.open("/new", CREATE_NEW).unwrap();
    assert_eq!(handle.as_file().unwrap().write(b"upper").unwrap(), 5);
    let node = upper.lookup(&upper_root, &"new".to_string()).unwrap();
    let file = upper.open(&node, 0).unwrap();
    let mut bytes = [0; 5];
    assert_eq!(file.read(&mut bytes).unwrap(), bytes.len());
    assert_eq!(&bytes, b"upper");
    assert!(matches!(
        lower.lookup(&lower_root, &"new".to_string()),
        Err(error) if error.kind == FileSystemErrorKind::NotFound
    ));
}

#[test_case]
fn test_overlayfs_mounts_do_not_alias_layer_ids_and_copy_up_preserves_ids() {
    use crate::fs::VfsManager;

    let lower = TmpFS::new(0);
    let upper = TmpFS::new(0);
    let lower_bin = lower
        .create(
            &lower.root_node(),
            &"bin".to_string(),
            FileType::Directory,
            0o755,
        )
        .unwrap();
    let lower_stemd = lower
        .create(
            &lower_bin,
            &"stemd".to_string(),
            FileType::RegularFile,
            0o755,
        )
        .unwrap();
    lower
        .open(&lower_stemd, 0x2)
        .unwrap()
        .write(b"stemd")
        .unwrap();
    let overlay = OverlayFS::new(
        Some(make_mount_and_entry(upper.clone())),
        vec![make_mount_and_entry(lower.clone())],
        "bootstrap-mounts".to_string(),
    )
    .unwrap();
    let vfs = VfsManager::new_with_root(overlay.clone());

    // Diskless bootstrap creates /dev in the upper layer before binding it.
    // Both layers allocate their first child the same underlying inode ID.
    vfs.create_dir("/dev").unwrap();
    let upper_dev = upper
        .lookup(&upper.root_node(), &"dev".to_string())
        .unwrap();
    assert_eq!(lower_bin.id(), upper_dev.id());
    let root = overlay.root_node();
    let bin = overlay.lookup(&root, &"bin".to_string()).unwrap();
    let dev = overlay.lookup(&root, &"dev".to_string()).unwrap();
    let stemd = overlay.lookup(&bin, &"stemd".to_string()).unwrap();
    let bin_id = bin.id();
    let stemd_id = stemd.id();
    assert_ne!(bin_id, dev.id());
    assert_ne!(stemd_id, bin_id);
    assert_ne!(stemd_id, dev.id());
    assert_ne!(root.id(), bin_id);

    let devices = Arc::new(VfsManager::new_with_root(TmpFS::new(0)));
    vfs.bind_mount_from(&devices, "/", "/dev").unwrap();
    let executable = vfs.open("/bin/stemd", 0).unwrap();
    let mut bytes = [0; 5];
    assert_eq!(executable.as_file().unwrap().read(&mut bytes).unwrap(), 5);
    assert_eq!(&bytes, b"stemd");

    for copied_up in [false, true] {
        if copied_up {
            // This copies both /bin and its file to newly allocated upper IDs.
            vfs.open("/bin/stemd", 0x2).unwrap();
            let upper_bin = upper
                .lookup(&upper.root_node(), &"bin".to_string())
                .unwrap();
            let upper_stemd = upper.lookup(&upper_bin, &"stemd".to_string()).unwrap();
            assert_ne!(upper_bin.id(), lower_bin.id());
            assert_ne!(upper_stemd.id(), lower_stemd.id());
        }

        let fresh_bin = overlay.lookup(&root, &"bin".to_string()).unwrap();
        let fresh_stemd = overlay.lookup(&fresh_bin, &"stemd".to_string()).unwrap();
        assert_eq!(fresh_bin.id(), bin_id);
        assert_eq!(fresh_stemd.id(), stemd_id);
        assert_eq!(bin.metadata().unwrap().file_id, bin_id);
        assert_eq!(stemd.metadata().unwrap().file_id, stemd_id);
        let root_entries = overlay.readdir(&root).unwrap();
        for (name, expected_id) in [("bin", bin_id), ("dev", dev.id())] {
            assert_eq!(
                root_entries
                    .iter()
                    .find(|entry| entry.name == name)
                    .unwrap()
                    .file_id,
                expected_id
            );
        }
        let bin_entries = overlay.readdir(&fresh_bin).unwrap();
        for (name, expected_id) in [(".", bin_id), ("..", root.id()), ("stemd", stemd_id)] {
            assert_eq!(
                bin_entries
                    .iter()
                    .find(|entry| entry.name == name)
                    .unwrap()
                    .file_id,
                expected_id
            );
        }
        let executable = vfs.open("/bin/stemd", 0).unwrap();
        assert_eq!(
            executable.as_file().unwrap().metadata().unwrap().file_id,
            stemd_id
        );
        assert_eq!(executable.as_file().unwrap().read(&mut bytes).unwrap(), 5);
        assert_eq!(&bytes, b"stemd");
    }
}

#[test_case]
fn test_overlayfs_basic() {
    /*
    Directory structure:

    lower:/
    ├── foo (file)
    ├── bar (file)
    upper:/
    ├── foo (file, overrides lower)
    ├── baz (file)

    OverlayFS root:
    ├── foo  (from upper)
    ├── bar  (from lower)
    ├── baz  (from upper)
    */
    let lower = TmpFS::new(0);
    let upper = TmpFS::new(0);

    // Create files in lower layer
    let lower_root = lower.root_node();
    lower
        .create(
            &lower_root.clone(),
            &"foo".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();
    lower
        .create(
            &lower_root.clone(),
            &"bar".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    // Create files in upper layer
    let upper_root = upper.root_node();
    upper
        .create(
            &upper_root.clone(),
            &"foo".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap(); // Override lower
    upper
        .create(
            &upper_root.clone(),
            &"baz".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    let (lower_mp, lower_entry) =
        make_mount_and_entry(lower.clone() as Arc<dyn FileSystemOperations>);
    let (upper_mp, upper_entry) =
        make_mount_and_entry(upper.clone() as Arc<dyn FileSystemOperations>);
    let overlay = OverlayFS::new(
        Some((upper_mp.clone(), upper_entry.clone())),
        vec![(lower_mp.clone(), lower_entry.clone())],
        "overlayfs".to_string(),
    )
    .unwrap();
    let root = overlay.root_node();
    // Test lookups
    let foo = overlay.lookup(&root, &"foo".to_string()).unwrap(); // Should be from upper
    assert_eq!(foo.metadata().unwrap().file_type, FileType::RegularFile);
    let bar = overlay.lookup(&root, &"bar".to_string()).unwrap(); // Should be from lower
    assert_eq!(bar.metadata().unwrap().file_type, FileType::RegularFile);
    let baz = overlay.lookup(&root, &"baz".to_string()).unwrap(); // Should be from upper
    assert_eq!(baz.metadata().unwrap().file_type, FileType::RegularFile);
}

#[test_case]
fn test_overlayfs_readdir() {
    /*
    Directory structure:

    lower:/
    ├── a (file)
    ├── b (file)
    upper:/
    ├── b (file, overrides lower)
    ├── c (file)

    OverlayFS root:
    ├── a
    ├── b (from upper)
    ├── c
    */
    let lower = TmpFS::new(0);
    let upper = TmpFS::new(0);

    let lower_root = lower.root_node();
    lower
        .create(
            &lower_root.clone(),
            &"a".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();
    lower
        .create(
            &lower_root.clone(),
            &"b".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    let upper_root = upper.root_node();
    upper
        .create(
            &upper_root.clone(),
            &"b".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap(); // Override
    upper
        .create(
            &upper_root.clone(),
            &"c".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    let (lower_mp, lower_entry) =
        make_mount_and_entry(lower.clone() as Arc<dyn FileSystemOperations>);
    let (upper_mp, upper_entry) =
        make_mount_and_entry(upper.clone() as Arc<dyn FileSystemOperations>);
    let overlay = OverlayFS::new(
        Some((upper_mp.clone(), upper_entry.clone())),
        vec![(lower_mp.clone(), lower_entry.clone())],
        "overlayfs".to_string(),
    )
    .unwrap();

    let root = overlay.root_node();
    let entries = overlay.readdir(&root).unwrap();
    let mut names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
    names.sort();

    // Should have . .. a b c (b from upper, not duplicated)
    assert_eq!(names, vec![".", "..", "a", "b", "c"]);
}

#[test_case]
fn test_overlayfs_copy_up() {
    /*
    Directory structure:

    lower:/
    ├── testfile (file, "lower content")
    upper:/
    (empty)

    After copy-up:
    upper:/
    ├── testfile (file, "upper content")

    OverlayFS root:
    ├── testfile (from upper after write)
    */
    let lower = TmpFS::new(0);
    let upper = TmpFS::new(0);

    // Create file in lower only
    let lower_root = lower.root_node();
    let lower_file = lower
        .create_labeled(
            &lower_root.clone(),
            &"testfile".to_string(),
            FileType::RegularFile,
            InodeAccess {
                owner: crate::shield::identity::ActiveIdentity {
                    principal: crate::shield::identity::Principal(70003),
                    group: crate::shield::identity::Group(80003),
                },
                mode: 0o640,
            },
            None,
            Some(&[1, 0, 4, 0, 42, 0, 0, 0]),
        )
        .unwrap();

    // Write content to lower file
    let lower_file_obj = lower.open(&lower_file, 1).unwrap(); // Write mode
    lower_file_obj.write(b"lower content").unwrap();

    let (lower_mp, lower_entry) =
        make_mount_and_entry(lower.clone() as Arc<dyn FileSystemOperations>);
    let (upper_mp, upper_entry) =
        make_mount_and_entry(upper.clone() as Arc<dyn FileSystemOperations>);
    let overlay = OverlayFS::new(
        Some((upper_mp.clone(), upper_entry.clone())),
        vec![(lower_mp.clone(), lower_entry.clone())],
        "overlayfs".to_string(),
    )
    .unwrap();

    // Open file for writing - should trigger copy-up
    let root = overlay.root_node();
    let overlay_file_node = overlay.lookup(&root, &"testfile".to_string()).unwrap();
    let overlay_file_obj = overlay.open(&overlay_file_node, 1).unwrap(); // Write mode

    // Write new content
    overlay_file_obj.write(b"upper content").unwrap();

    // Verify upper layer now has the file
    let upper_root = upper.root_node();
    let upper_file = upper.lookup(&upper_root, &"testfile".to_string()).unwrap();
    assert_eq!(
        upper_file
            .get_xattr(scarlet_abi::shield::FILE_ACCESS_ACL)
            .unwrap(),
        [1, 0, 4, 0, 42, 0, 0, 0]
    );
    let access = upper_file.metadata().unwrap().permissions.inode().unwrap();
    assert_eq!(
        (access.mode, access.owner.principal.0, access.owner.group.0),
        (0o640, 70003, 80003)
    );
    let upper_file_obj = upper.open(&upper_file, 0).unwrap(); // Read mode
    let mut buffer = [0u8; 32];
    let bytes_read = upper_file_obj.read(&mut buffer).unwrap();
    assert_eq!(&buffer[..bytes_read], b"upper content");

    // Verify lower layer still has original content
    let mut lower_buffer = [0u8; 32];
    let lower_file_obj = lower.open(&lower_file, 1).unwrap(); // Write mode
    lower_file_obj.write(b"lower content").unwrap();
    lower_file_obj.seek(SeekFrom::Start(0)).unwrap();
    let lower_bytes_read = lower_file_obj.read(&mut lower_buffer).unwrap();
    assert_eq!(&lower_buffer[..lower_bytes_read], b"lower content");
}

#[test_case]
fn test_overlayfs_whiteout() {
    /*
    Directory structure:

    lower:/
    ├── hideme (file)
    upper:/
    (empty)

    After remove:
    upper:/
    ├── .wh.hideme (whiteout)

    OverlayFS root:
    (no hideme)
    */
    let lower = TmpFS::new(0);
    let upper = TmpFS::new(0);

    // Create file in lower
    let lower_root = lower.root_node();
    lower
        .create(
            &lower_root.clone(),
            &"hideme".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    let (lower_mp, lower_entry) =
        make_mount_and_entry(lower.clone() as Arc<dyn FileSystemOperations>);
    let (upper_mp, upper_entry) =
        make_mount_and_entry(upper.clone() as Arc<dyn FileSystemOperations>);
    let overlay = OverlayFS::new(
        Some((upper_mp.clone(), upper_entry.clone())),
        vec![(lower_mp.clone(), lower_entry.clone())],
        "overlayfs".to_string(),
    )
    .unwrap();

    // Remove file - should create whiteout
    let root = overlay.root_node();
    overlay.remove(&root, &"hideme".to_string()).unwrap();

    // File should no longer be visible
    assert!(overlay.lookup(&root, &"hideme".to_string()).is_err());

    // Verify whiteout file exists in upper
    let upper_root = upper.root_node();
    assert!(upper.lookup(&upper_root, &".wh.hideme".to_string()).is_ok());
}

#[test_case]
fn test_overlayfs_read_only() {
    /*
    Directory structure:

    lower:/
    ├── readonly (file)
    upper:/
    (empty)

    OverlayFS is read-only (no upper layer)
    OverlayFS root:
    ├── readonly (readable, not writable)
    */
    let lower = TmpFS::new(0);

    // Create file in lower
    let lower_root = lower.root_node();
    lower
        .create(
            &lower_root.clone(),
            &"readonly".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    let (lower_mp, lower_entry) =
        make_mount_and_entry(lower.clone() as Arc<dyn FileSystemOperations>);
    // Create read-only overlay (no upper layer)
    let overlay =
        OverlayFS::new(None, vec![(lower_mp, lower_entry)], "overlayfs".to_string()).unwrap();

    assert!(overlay.is_read_only());

    // Should be able to read
    let root = overlay.root_node();
    let file_node = overlay
        .lookup(&root.clone(), &"readonly".to_string())
        .unwrap();
    let _file_obj = overlay.open(&file_node, 0).unwrap(); // Read mode

    // Should not be able to write
    let root = overlay.root_node();
    let file_node = overlay
        .lookup(&root.clone(), &"readonly".to_string())
        .unwrap();
    assert!(overlay.open(&file_node, 1).is_err()); // Write mode

    // Should not be able to create
    let root = overlay.root_node();
    assert!(
        overlay
            .create(&root, &"newfile".to_string(), FileType::RegularFile, 0o644)
            .is_err()
    );
}

#[test_case]
fn test_overlayfs_upper_dir_remove_whiteout() {
    /*
    Directory structure:

    lower:/
    ├── dir1/
    upper:/
    ├── dir1/

    After remove:
    upper:/
    ├── .wh.dir1 (whiteout)

    OverlayFS root:
    (no dir1)
    */
    let lower = TmpFS::new(0);
    let upper = TmpFS::new(0);

    // Create a directory named "dir1" in both lower and upper layers
    let lower_root = lower.root_node();
    lower
        .create(&lower_root, &"dir1".to_string(), FileType::Directory, 0o755)
        .unwrap();
    let upper_root = upper.root_node();
    upper
        .create(&upper_root, &"dir1".to_string(), FileType::Directory, 0o755)
        .unwrap();

    let (lower_mp, lower_entry) =
        make_mount_and_entry(lower.clone() as Arc<dyn FileSystemOperations>);
    let (upper_mp, upper_entry) =
        make_mount_and_entry(upper.clone() as Arc<dyn FileSystemOperations>);
    let overlay = OverlayFS::new(
        Some((upper_mp.clone(), upper_entry.clone())),
        vec![(lower_mp.clone(), lower_entry.clone())],
        "overlayfs".to_string(),
    )
    .unwrap();
    let root = overlay.root_node();

    // Remove dir1 via OverlayFS
    overlay.remove(&root, &"dir1".to_string()).unwrap();

    // Confirm that dir1 is no longer visible from OverlayFS
    assert!(overlay.lookup(&root, &"dir1".to_string()).is_err());

    // Confirm that a whiteout file was created in the upper layer
    let upper_dir1_whiteout = upper.lookup(&upper_root, &".wh.dir1".to_string());
    assert!(upper_dir1_whiteout.is_ok());
}

#[test_case]
fn test_overlayfs_lower_mount_visibility_and_whiteout() {
    /*
    Directory/mount structure:

    lower:/
    └── dir1/
        └── mnt/ (mount point)
    mount_fs:/
    └── file_in_mount (file)

    bind mount:
    mount_fs:/  →  lower:/dir1/mnt

    OverlayFS lower: /dir1/mnt
    OverlayFS root:
    └── file_in_mount
    */
    use crate::fs::vfs_v2::manager::VfsManager;
    use alloc::sync::Arc;

    let lower = TmpFS::new(0);
    let upper = TmpFS::new(0);
    let mount_fs = TmpFS::new(0);

    // Initialize lower_mgr and mount_mgr with new_with_root
    let lower_mgr = VfsManager::new_with_root(lower.clone());
    let mount_mgr = VfsManager::new_with_root(mount_fs.clone());

    // Create /dir1/mnt in lower_mgr
    let lower_root = lower.root_node();
    let dir1 = lower
        .create(&lower_root, &"dir1".to_string(), FileType::Directory, 0o755)
        .unwrap();
    let _mnt = lower
        .create(&dir1, &"mnt".to_string(), FileType::Directory, 0o755)
        .unwrap();
    // Create a file in mount_fs
    let mount_root = mount_fs.root_node();
    mount_fs
        .create(
            &mount_root,
            &"file_in_mount".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    // bind mount: mount_mgr:/ → lower_mgr:/dir1/mnt
    lower_mgr
        .bind_mount_from(&Arc::new(mount_mgr), "/", "/dir1/mnt")
        .unwrap();

    // Use /dir1/mnt in lower_mgr as the lower layer for OverlayFS
    let (mnt_entry, _) = lower_mgr.resolve_path("/dir1/mnt").unwrap();
    let mnt_mp = make_mount(lower.clone() as Arc<dyn FileSystemOperations>);
    let (upper_mp, upper_entry) =
        make_mount_and_entry(upper.clone() as Arc<dyn FileSystemOperations>);
    let overlay = OverlayFS::new(
        Some((upper_mp.clone(), upper_entry.clone())),
        vec![(mnt_mp.clone(), mnt_entry.clone())],
        "overlayfs".to_string(),
    )
    .unwrap();
    let root = overlay.root_node();

    // Confirm that file_in_mount is visible via OverlayFS
    let file_node = overlay.lookup(&root, &"file_in_mount".to_string()).unwrap();
    assert_eq!(
        file_node.metadata().unwrap().file_type,
        FileType::RegularFile
    );

    // Remove file_in_mount via OverlayFS (whiteout)
    overlay.remove(&root, &"file_in_mount".to_string()).unwrap();
    // Confirm that file_in_mount is no longer visible
    assert!(overlay.lookup(&root, &"file_in_mount".to_string()).is_err());
    // Confirm that a whiteout file was created in the upper layer
    let upper_root = upper.root_node();
    assert!(
        upper
            .lookup(&upper_root, &".wh.file_in_mount".to_string())
            .is_ok()
    );
}

#[test_case]
fn test_overlayfs_nested_mnt_bind_mounts() {
    /*
    Directory/mount structure:

    lower:/
    └── mnt/ (mount point)
    mount1:/
    └── file1 (file)
    mount2:/
    └── file2 (file)

    bind mount:
    mount1:/      → lower:/mnt
    mount2:/      → lower:/mnt/child

    Resulting structure:
    /mnt
    ├── file1      (from mount1)
    └── child/     (mount point)
        └── file2  (from mount2)

    OverlayFS lower: /mnt
    OverlayFS root:
    ├── file1
    └── child/
    OverlayFS /mnt/child:
    └── file2
    */
    use crate::fs::vfs_v2::manager::VfsManager;
    use alloc::sync::Arc;

    // Prepare each FS
    let lower = TmpFS::new(0);
    let mount1 = TmpFS::new(0);
    let mount2 = TmpFS::new(0);

    // Create /mnt/child in lower
    let lower_root = lower.root_node();
    let _mnt = lower
        .create(&lower_root, &"mnt".to_string(), FileType::Directory, 0o755)
        .unwrap();

    // Create mount1:/file1, mount2:/file2
    let mount1_root = mount1.root_node();
    mount1
        .create(
            &mount1_root,
            &"file1".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();
    let _child = lower
        .create(
            &mount1_root,
            &"child".to_string(),
            FileType::Directory,
            0o755,
        )
        .unwrap();

    let mount2_root = mount2.root_node();
    mount2
        .create(
            &mount2_root,
            &"file2".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    // Bind mount with VfsManager
    let lower_mgr = VfsManager::new_with_root(lower.clone());
    let mount1_mgr = VfsManager::new_with_root(mount1.clone());
    let mount2_mgr = VfsManager::new_with_root(mount2.clone());
    lower_mgr
        .bind_mount_from(&Arc::new(mount1_mgr), "/", "/mnt")
        .unwrap();
    lower_mgr
        .bind_mount_from(&Arc::new(mount2_mgr), "/", "/mnt/child")
        .unwrap();

    // Check the lower_mgr's readdir for /mnt and /mnt/child
    // Expected structure:
    // /mnt
    // ├── file1      ← from mount1
    // └── child
    //     └── file2  ← from mount2
    let entries = lower_mgr.readdir("/mnt").unwrap();
    assert!(entries.iter().any(|e| e.name == "file1"));
    assert!(entries.iter().any(|e| e.name == "child"));
    let entries = lower_mgr.readdir("/mnt/child").unwrap();
    assert!(entries.iter().any(|e| e.name == "file2"));

    // Get VfsEntry and MountPoint for lower:/mnt
    let (mnt_entry, mnt_mp) = lower_mgr.mount_tree.resolve_path("/mnt").unwrap();
    // Check mnt_mp has child mount
    let children = &mnt_mp.children;
    assert!(children.read().values().any(|c| *c.path.read() == "child"));

    // Upper layer is an empty TmpFS
    let upper = TmpFS::new(0);
    let (upper_mp, upper_entry) =
        make_mount_and_entry(upper.clone() as Arc<dyn FileSystemOperations>);

    // Create OverlayFS
    let overlay = OverlayFS::new(
        Some((upper_mp, upper_entry)),
        vec![(mnt_mp, mnt_entry.clone())],
        "overlayfs".to_string(),
    )
    .unwrap();
    let root = overlay.root_node();

    // file1 and child should be visible at OverlayFS root
    let entries = overlay.readdir(&root).unwrap();
    let mut names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
    names.sort();
    assert!(names.contains(&"file1"));
    assert!(names.contains(&"child"));

    // file2 should be visible in child directory
    let child_node = overlay.lookup(&root, &"child".to_string()).unwrap();
    let child_entries = overlay.readdir(&child_node).unwrap();
    let child_names: Vec<_> = child_entries.iter().map(|e| e.name.as_str()).collect();
    assert!(child_names.contains(&"file2"));
}

#[test_case]
fn test_overlayfs_cross_vfs() {
    /*
    Cross-VFS overlay test:

    VFS1 (base_vfs) with lower layer:
    └── system/
        ├── lib.txt (file)
        └── config.txt (file)

    VFS2 (container_vfs) with upper layer:
    └── overlay/
        ├── config.txt (file, overrides lower)
        └── app.txt (file, new)

    Expected result in overlay:
    ├── lib.txt (from VFS1/system)
    ├── config.txt (from VFS2/overlay, overrides VFS1)
    └── app.txt (from VFS2/overlay)
    */

    // Create two separate VfsManager instances to simulate cross-VFS scenario
    use crate::fs::vfs_v2::manager::VfsManager;

    let base_vfs = Arc::new(VfsManager::new());
    let container_vfs = Arc::new(VfsManager::new());

    // Create filesystems for each VFS
    let base_fs = TmpFS::new(0);
    let container_fs = TmpFS::new(0);

    // Mount filesystems in their respective VFS managers
    base_vfs.mount(base_fs.clone(), "/", 0).unwrap();
    container_vfs.mount(container_fs.clone(), "/", 0).unwrap();

    // Setup base VFS: create /system directory with files
    let base_root = base_fs.root_node();
    let system_dir = base_fs
        .create(
            &base_root,
            &"system".to_string(),
            FileType::Directory,
            0o755,
        )
        .unwrap();

    // Create files in base system
    let lib_file = base_fs
        .create(
            &system_dir,
            &"lib.txt".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();
    let config_file = base_fs
        .create(
            &system_dir,
            &"config.txt".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    // Write content to base files
    let lib_content = b"Base library file";
    let config_content = b"Base config file";

    let lib_obj = base_fs.open(&lib_file, 0o2).unwrap(); // Write mode
    lib_obj.write(lib_content).unwrap();

    let config_obj = base_fs.open(&config_file, 0o2).unwrap(); // Write mode
    config_obj.write(config_content).unwrap();

    // Setup container VFS: create /overlay directory with files
    let container_root = container_fs.root_node();
    let overlay_dir = container_fs
        .create(
            &container_root,
            &"overlay".to_string(),
            FileType::Directory,
            0o755,
        )
        .unwrap();

    // Create files in container overlay (one overrides, one is new)
    let override_config = container_fs
        .create(
            &overlay_dir,
            &"config.txt".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();
    let app_file = container_fs
        .create(
            &overlay_dir,
            &"app.txt".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    // Write content to container files
    let override_content = b"Container config override";
    let app_content = b"Container app file";

    let override_obj = container_fs.open(&override_config, 0o2).unwrap(); // Write mode
    override_obj.write(override_content).unwrap();

    let app_obj = container_fs.open(&app_file, 0o2).unwrap(); // Write mode
    app_obj.write(app_content).unwrap();

    // Create cross-VFS overlay using the new API
    let overlay = OverlayFS::new_from_paths_and_vfs(
        Some((&container_vfs, "/overlay")), // Upper layer from container VFS
        vec![(&base_vfs, "/system")],       // Lower layer from base VFS
        "cross_vfs_test",
    )
    .unwrap();

    let overlay_root = overlay.root_node();

    // Test 1: Verify all expected files are visible
    let entries = overlay.readdir(&overlay_root).unwrap();
    let mut names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
    names.sort();

    assert!(names.contains(&"lib.txt")); // From base VFS
    assert!(names.contains(&"config.txt")); // From container VFS (overrides base)
    assert!(names.contains(&"app.txt")); // From container VFS (new)
    assert_eq!(names.len(), 5); // Should have . .. lib.txt config.txt app.txt

    // Test 2: Verify config.txt comes from upper layer (container VFS)
    let config_node = overlay
        .lookup(&overlay_root, &"config.txt".to_string())
        .unwrap();
    let config_read_obj = overlay.open(&config_node, 0).unwrap(); // Read mode
    let mut config_buffer = vec![0u8; 128];
    let config_bytes_read = config_read_obj.read(&mut config_buffer).unwrap();
    let config_data = &config_buffer[..config_bytes_read];
    assert_eq!(config_data, override_content); // Should be container version

    // Test 3: Verify lib.txt comes from lower layer (base VFS)
    let lib_node = overlay
        .lookup(&overlay_root, &"lib.txt".to_string())
        .unwrap();
    let lib_read_obj = overlay.open(&lib_node, 0).unwrap(); // Read mode
    let mut lib_buffer = vec![0u8; 128];
    let lib_bytes_read = lib_read_obj.read(&mut lib_buffer).unwrap();
    let lib_data = &lib_buffer[..lib_bytes_read];
    assert_eq!(lib_data, lib_content); // Should be base version

    // Test 4: Verify app.txt comes from upper layer (container VFS)
    let app_node = overlay
        .lookup(&overlay_root, &"app.txt".to_string())
        .unwrap();
    let app_read_obj = overlay.open(&app_node, 0).unwrap(); // Read mode
    let mut app_buffer = vec![0u8; 128];
    let app_bytes_read = app_read_obj.read(&mut app_buffer).unwrap();
    let app_data = &app_buffer[..app_bytes_read];
    assert_eq!(app_data, app_content); // Should be container version

    // Test 5: Verify write operations go to upper layer (container VFS)
    let new_file = overlay
        .create(
            &overlay_root,
            &"new.txt".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();
    let new_obj = overlay.open(&new_file, 0o2).unwrap(); // Write mode
    let new_content = b"New file content";
    new_obj.write(new_content).unwrap();

    // Verify the file appears in the overlay
    let updated_entries = overlay.readdir(&overlay_root).unwrap();
    let updated_names: Vec<_> = updated_entries.iter().map(|e| e.name.as_str()).collect();
    assert!(updated_names.contains(&"new.txt"));

    // Verify we can read back what we wrote
    let read_new_node = overlay
        .lookup(&overlay_root, &"new.txt".to_string())
        .unwrap();
    let read_new_obj = overlay.open(&read_new_node, 0).unwrap(); // Read mode
    let mut read_buffer = vec![0u8; 128];
    let read_bytes = read_new_obj.read(&mut read_buffer).unwrap();
    let read_data = &read_buffer[..read_bytes];
    assert_eq!(read_data, new_content);
}

#[test_case]
fn test_overlayfs_cross_vfs_multi_layer() {
    /*
    Multi-layer cross-VFS overlay test:

    VFS1 with layer1:
    └── base/
        └── base.txt

    VFS2 with layer2:
    └── middle/
        ├── base.txt (overrides VFS1)
        └── middle.txt

    VFS3 with upper layer:
    └── top/
        ├── middle.txt (overrides VFS2)
        └── top.txt

    Expected overlay result:
    ├── base.txt (from VFS2/middle, overrides VFS1)
    ├── middle.txt (from VFS3/top, overrides VFS2)
    └── top.txt (from VFS3/top)
    */

    use crate::fs::vfs_v2::manager::VfsManager;

    // Create three VFS managers
    let vfs1 = Arc::new(VfsManager::new());
    let vfs2 = Arc::new(VfsManager::new());
    let vfs3 = Arc::new(VfsManager::new());

    // Create filesystems
    let fs1 = TmpFS::new(0);
    let fs2 = TmpFS::new(0);
    let fs3 = TmpFS::new(0);

    // Mount filesystems
    vfs1.mount(fs1.clone(), "/", 0).unwrap();
    vfs2.mount(fs2.clone(), "/", 0).unwrap();
    vfs3.mount(fs3.clone(), "/", 0).unwrap();

    // Setup VFS1 (bottom layer)
    let root1 = fs1.root_node();
    let base_dir = fs1
        .create(&root1, &"base".to_string(), FileType::Directory, 0o755)
        .unwrap();
    let base_file = fs1
        .create(
            &base_dir,
            &"base.txt".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();
    let base_obj = fs1.open(&base_file, 0o2).unwrap();
    base_obj.write(b"VFS1 base content").unwrap();

    // Setup VFS2 (middle layer)
    let root2 = fs2.root_node();
    let middle_dir = fs2
        .create(&root2, &"middle".to_string(), FileType::Directory, 0o755)
        .unwrap();
    let override_base = fs2
        .create(
            &middle_dir,
            &"base.txt".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();
    let middle_file = fs2
        .create(
            &middle_dir,
            &"middle.txt".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    let override_obj = fs2.open(&override_base, 0o2).unwrap();
    override_obj.write(b"VFS2 base override").unwrap();
    let middle_obj = fs2.open(&middle_file, 0o2).unwrap();
    middle_obj.write(b"VFS2 middle content").unwrap();

    // Setup VFS3 (top layer)
    let root3 = fs3.root_node();
    let top_dir = fs3
        .create(&root3, &"top".to_string(), FileType::Directory, 0o755)
        .unwrap();
    let override_middle = fs3
        .create(
            &top_dir,
            &"middle.txt".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();
    let top_file = fs3
        .create(
            &top_dir,
            &"top.txt".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    let override_middle_obj = fs3.open(&override_middle, 0o2).unwrap();
    override_middle_obj.write(b"VFS3 middle override").unwrap();
    let top_obj = fs3.open(&top_file, 0o2).unwrap();
    top_obj.write(b"VFS3 top content").unwrap();

    // Create multi-layer cross-VFS overlay
    let overlay = OverlayFS::new_from_paths_and_vfs(
        Some((&vfs3, "/top")), // Upper from VFS3
        vec![
            (&vfs2, "/middle"), // Middle from VFS2
            (&vfs1, "/base"),   // Base from VFS1
        ],
        "multi_cross_vfs_test",
    )
    .unwrap();

    let overlay_root = overlay.root_node();

    // Verify all files are visible
    let entries = overlay.readdir(&overlay_root).unwrap();
    let mut names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
    names.sort();

    assert!(names.contains(&"base.txt"));
    assert!(names.contains(&"middle.txt"));
    assert!(names.contains(&"top.txt"));
    assert_eq!(names.len(), 5); // Should have . .. base.txt middle.txt top.txt

    // Verify base.txt comes from VFS2 (overrides VFS1)
    let base_node = overlay
        .lookup(&overlay_root, &"base.txt".to_string())
        .unwrap();
    let base_read_obj = overlay.open(&base_node, 0).unwrap();
    let mut buffer = vec![0u8; 128];
    let bytes_read = base_read_obj.read(&mut buffer).unwrap();
    assert_eq!(&buffer[..bytes_read], b"VFS2 base override");

    // Verify middle.txt comes from VFS3 (overrides VFS2)
    let middle_node = overlay
        .lookup(&overlay_root, &"middle.txt".to_string())
        .unwrap();
    let middle_read_obj = overlay.open(&middle_node, 0).unwrap();
    let mut buffer = vec![0u8; 128];
    let bytes_read = middle_read_obj.read(&mut buffer).unwrap();
    assert_eq!(&buffer[..bytes_read], b"VFS3 middle override");

    // Verify top.txt comes from VFS3
    let top_node = overlay
        .lookup(&overlay_root, &"top.txt".to_string())
        .unwrap();
    let top_read_obj = overlay.open(&top_node, 0).unwrap();
    let mut buffer = vec![0u8; 128];
    let bytes_read = top_read_obj.read(&mut buffer).unwrap();
    assert_eq!(&buffer[..bytes_read], b"VFS3 top content");
}

#[test_case]
fn test_overlayfs_simple_readdir() {
    /*
    Simple test to verify basic overlay readdir functionality
    */
    let lower = TmpFS::new(0);
    let upper = TmpFS::new(0);

    // Create one file in each layer
    let lower_root = lower.root_node();
    lower
        .create(
            &lower_root,
            &"lower_file".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    let upper_root = upper.root_node();
    upper
        .create(
            &upper_root,
            &"upper_file".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    // Create overlay
    let (lower_mp, lower_entry) =
        make_mount_and_entry(lower.clone() as Arc<dyn FileSystemOperations>);
    let (upper_mp, upper_entry) =
        make_mount_and_entry(upper.clone() as Arc<dyn FileSystemOperations>);
    let overlay = OverlayFS::new(
        Some((upper_mp, upper_entry)),
        vec![(lower_mp, lower_entry)],
        "simple_test".to_string(),
    )
    .unwrap();

    // Test readdir
    let root = overlay.root_node();
    let entries = overlay.readdir(&root).unwrap();
    let mut names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
    names.sort();

    // Should contain both files
    assert!(names.contains(&"lower_file"));
    assert!(names.contains(&"upper_file"));
    assert!(names.contains(&"."));
    assert!(names.contains(&".."));
    assert_eq!(names.len(), 4); // ., .., lower_file, upper_file
}

#[test_case]
fn test_overlayfs_directory_read() {
    use crate::fs::DirectoryEntry;

    /*
    Test directory read operations (not readdir, but reading directory via StreamOps::read)
    This tests the OverlayDirectoryObject implementation

    Directory structure:
    lower:/
    ├── lower_file (file)
    ├── shared_dir/ (directory)
    upper:/
    ├── upper_file (file)
    ├── shared_dir/ (directory, merged with lower)

    Expected read result should merge both layers
    */

    let lower: Arc<dyn FileSystemOperations> = TmpFS::new(0);
    let upper: Arc<dyn FileSystemOperations> = TmpFS::new(0);

    // Create files and directories in lower layer
    let lower_root = lower.root_node();
    let _lower_file = lower
        .create(
            &lower_root,
            &"lower_file".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();
    let _lower_shared_dir = lower
        .create(
            &lower_root,
            &"shared_dir".to_string(),
            FileType::Directory,
            0o755,
        )
        .unwrap();

    // Create files and directories in upper layer
    let upper_root = upper.root_node();
    let _upper_file = upper
        .create(
            &upper_root,
            &"upper_file".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();
    let _upper_shared_dir = upper
        .create(
            &upper_root,
            &"shared_dir".to_string(),
            FileType::Directory,
            0o755,
        )
        .unwrap();

    // Create overlay filesystem
    let (upper_mount, upper_entry) = make_mount_and_entry(upper.clone());
    let (lower_mount, lower_entry) = make_mount_and_entry(lower.clone());

    let overlay = OverlayFS::new(
        Some((upper_mount, upper_entry)),
        vec![(lower_mount, lower_entry)],
        "test_overlay".to_string(),
    )
    .unwrap();

    // Keep TmpFS instances alive
    let _keep_upper_alive = upper;
    let _keep_lower_alive = lower;

    // Get overlay root node
    let overlay_root = overlay.root_node();

    // Open the root directory for reading
    let dir_file = overlay.open(&overlay_root, 0).unwrap(); // O_RDONLY

    // Read directory entries one by one using StreamOps::read
    let mut found_entries = Vec::new();

    loop {
        let mut buffer = vec![0u8; 512]; // Buffer for one directory entry
        let bytes_read = dir_file.read(&mut buffer).unwrap();
        if bytes_read == 0 {
            break; // EOF
        }

        // Parse the directory entry from the buffer
        assert!(bytes_read >= core::mem::size_of::<DirectoryEntry>());
        let dir_entry =
            unsafe { core::ptr::read_unaligned(buffer.as_ptr().cast::<DirectoryEntry>()) };

        // Extract the name from the directory entry
        let name_bytes = unsafe {
            core::slice::from_raw_parts(dir_entry.name.as_ptr(), dir_entry.name_len as usize)
        };
        let name = core::str::from_utf8(name_bytes).unwrap().to_string();
        found_entries.push(name);
    }

    // Verify that we found entries from both layers
    assert!(found_entries.contains(&"lower_file".to_string()));
    assert!(found_entries.contains(&"upper_file".to_string()));
    assert!(found_entries.contains(&"shared_dir".to_string()));
    assert!(found_entries.contains(&".".to_string()));
    assert!(found_entries.contains(&"..".to_string()));

    // Should have exactly 5 entries: ., .., lower_file, upper_file, shared_dir
    assert_eq!(found_entries.len(), 5);
}

#[test_case]
fn test_overlayfs_directory_read_whiteout() {
    use crate::fs::DirectoryEntry;

    /*
    Test directory read with whiteout files - whiteout files should hide lower layer entries

    Directory structure:
    lower:/
    ├── hidden_file (file)
    ├── visible_file (file)
    upper:/
    ├── .wh.hidden_file (whiteout for hidden_file)
    ├── upper_file (file)

    Expected: hidden_file should not appear in read results
    */

    let lower: Arc<dyn FileSystemOperations> = TmpFS::new(0);
    let upper: Arc<dyn FileSystemOperations> = TmpFS::new(0);

    // Create files in lower layer
    let lower_root = lower.root_node();
    let _hidden_file = lower
        .create(
            &lower_root,
            &"hidden_file".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();
    let _visible_file = lower
        .create(
            &lower_root,
            &"visible_file".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    // Create whiteout and file in upper layer
    let upper_root = upper.root_node();
    let _whiteout = upper
        .create(
            &upper_root,
            &".wh.hidden_file".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();
    let _upper_file = upper
        .create(
            &upper_root,
            &"upper_file".to_string(),
            FileType::RegularFile,
            0o644,
        )
        .unwrap();

    // Create overlay filesystem
    let (upper_mount, upper_entry) = make_mount_and_entry(upper.clone());
    let (lower_mount, lower_entry) = make_mount_and_entry(lower.clone());

    let overlay = OverlayFS::new(
        Some((upper_mount, upper_entry)),
        vec![(lower_mount, lower_entry)],
        "test_overlay".to_string(),
    )
    .unwrap();

    // Keep filesystem instances alive for the test
    let _keep_upper_alive = upper;
    let _keep_lower_alive = lower;

    // Get overlay root node
    let overlay_root = overlay.root_node();

    // Open the root directory for reading
    let dir_file = overlay.open(&overlay_root, 0).unwrap(); // O_RDONLY

    // Read directory entries
    let mut found_entries = Vec::new();

    loop {
        let mut buffer = vec![0u8; 512]; // Buffer for one directory entry
        let bytes_read = dir_file.read(&mut buffer).unwrap();
        if bytes_read == 0 {
            break; // EOF
        }

        assert!(bytes_read >= core::mem::size_of::<DirectoryEntry>());
        let dir_entry =
            unsafe { core::ptr::read_unaligned(buffer.as_ptr().cast::<DirectoryEntry>()) };

        let name_bytes = unsafe {
            core::slice::from_raw_parts(dir_entry.name.as_ptr(), dir_entry.name_len as usize)
        };
        let name = core::str::from_utf8(name_bytes).unwrap().to_string();
        found_entries.push(name);
    }

    // Verify whiteout behavior
    assert!(!found_entries.contains(&"hidden_file".to_string())); // Should be hidden by whiteout
    assert!(!found_entries.contains(&".wh.hidden_file".to_string())); // Whiteout itself should not appear
    assert!(found_entries.contains(&"visible_file".to_string())); // Should be visible
    assert!(found_entries.contains(&"upper_file".to_string())); // Should be visible
    assert!(found_entries.contains(&".".to_string()));
    assert!(found_entries.contains(&"..".to_string()));

    // Should have exactly 4 entries: ., .., visible_file, upper_file
    assert_eq!(found_entries.len(), 4);
}

// Layers stacked as unpacked OCI image layers are: whiteouts and opaque
// directories in lower layers apply to the layers below them.

/// An overlay of an upper layer over three lower layers, topmost first.
fn stacked() -> (Arc<TmpFS>, [Arc<TmpFS>; 3], Arc<OverlayFS>) {
    let upper = TmpFS::new(0);
    let lowers = [TmpFS::new(0), TmpFS::new(0), TmpFS::new(0)];
    let overlay = OverlayFS::new(
        Some(make_mount_and_entry(upper.clone())),
        lowers
            .iter()
            .map(|lower| make_mount_and_entry(lower.clone()))
            .collect(),
        "stacked".to_string(),
    )
    .unwrap();
    (upper, lowers, overlay)
}

/// Makes `path` in `fs`, with the directories above it: a file holding
/// `bytes`, or a directory when `bytes` is None.
fn put(fs: &dyn FileSystemOperations, path: &str, bytes: Option<&[u8]>) {
    let mut parent = fs.root_node();
    let (dirs, name) = path
        .trim_start_matches('/')
        .rsplit_once('/')
        .unwrap_or(("", path.trim_start_matches('/')));
    for part in dirs.split('/').filter(|part| !part.is_empty()) {
        parent = match fs.lookup(&parent, &part.to_string()) {
            Ok(node) => node,
            Err(_) => fs
                .create(&parent, &part.to_string(), FileType::Directory, 0o755)
                .unwrap(),
        };
    }
    match bytes {
        Some(bytes) => {
            rename_file(fs, &parent, name, bytes);
        }
        None => {
            fs.create(&parent, &name.to_string(), FileType::Directory, 0o755)
                .unwrap();
        }
    }
}

/// The node at `path` in `fs`, walking it one name at a time.
fn walk(
    fs: &dyn FileSystemOperations,
    path: &str,
) -> Result<Arc<dyn crate::fs::VfsNode>, crate::fs::FileSystemError> {
    let mut node = fs.root_node();
    for part in path.split('/').filter(|part| !part.is_empty()) {
        node = fs.lookup(&node, &part.to_string())?;
    }
    Ok(node)
}

/// The names the overlay lists at `path`, through readdir and through reading
/// the directory, which must agree.
fn listing(overlay: &OverlayFS, path: &str) -> Vec<alloc::string::String> {
    use crate::fs::DirectoryEntry;
    let node = walk(overlay, path).unwrap();
    let mut listed: Vec<_> = overlay
        .readdir(&node)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .filter(|name| name != "." && name != "..")
        .collect();
    listed.sort();
    let directory = overlay.open(&node, 0).unwrap();
    let mut read = Vec::new();
    loop {
        let mut buffer = vec![0u8; 512];
        let count = directory.read(&mut buffer).unwrap();
        if count == 0 {
            break;
        }
        let entry = unsafe { core::ptr::read_unaligned(buffer.as_ptr().cast::<DirectoryEntry>()) };
        let name = core::str::from_utf8(&entry.name[..entry.name_len as usize])
            .unwrap()
            .to_string();
        if name != "." && name != ".." {
            read.push(name);
        }
    }
    read.sort();
    assert_eq!(
        listed, read,
        "readdir and directory reads disagree at {path}"
    );
    listed
}

fn names(names: &[&str]) -> Vec<alloc::string::String> {
    names.iter().map(|name| name.to_string()).collect()
}

#[test_case]
fn test_overlay_lower_whiteout_hides_only_deeper_layers() {
    let (_, [first, second, third], overlay) = stacked();
    put(first.as_ref(), "/.wh.gone", Some(b""));
    put(second.as_ref(), "/gone", Some(b"second"));
    put(third.as_ref(), "/gone", Some(b"third"));
    put(first.as_ref(), "/shown", Some(b"first"));
    put(second.as_ref(), "/.wh.shown", Some(b""));
    put(third.as_ref(), "/.wh.shown", Some(b""));
    put(third.as_ref(), "/kept", Some(b"third"));

    assert_eq!(
        walk(overlay.as_ref(), "/gone").unwrap_err().kind,
        FileSystemErrorKind::NotFound
    );
    let shown = walk(overlay.as_ref(), "/shown").unwrap();
    assert_eq!(rename_contents(overlay.as_ref(), &shown), b"first");
    assert!(walk(overlay.as_ref(), "/.wh.gone").is_err());
    assert_eq!(listing(&overlay, "/"), names(&["kept", "shown"]));
}

#[test_case]
fn test_overlay_directory_whiteout_hides_deeper_children_of_recreated_directory() {
    let (_, [first, second, third], overlay) = stacked();
    put(third.as_ref(), "/dir/old", Some(b"third"));
    put(third.as_ref(), "/dir/sub/deep", Some(b"third"));
    put(second.as_ref(), "/.wh.dir", Some(b""));
    put(first.as_ref(), "/dir/new", Some(b"first"));

    assert!(walk(overlay.as_ref(), "/dir/new").is_ok());
    assert!(walk(overlay.as_ref(), "/dir/old").is_err());
    assert!(walk(overlay.as_ref(), "/dir/sub/deep").is_err());
    assert_eq!(listing(&overlay, "/dir"), names(&["new"]));
}

#[test_case]
fn test_overlay_opaque_directory_hides_deeper_layers() {
    let (upper, [_, second, third], overlay) = stacked();
    put(third.as_ref(), "/d/deep", Some(b"third"));
    put(third.as_ref(), "/d/sub/file", Some(b"third"));
    put(second.as_ref(), "/d/.wh..wh..opq", Some(b""));
    put(second.as_ref(), "/d/mine", Some(b"second"));
    put(upper.as_ref(), "/d/up", Some(b"upper"));

    assert_eq!(listing(&overlay, "/d"), names(&["mine", "up"]));
    assert!(walk(overlay.as_ref(), "/d/deep").is_err());
    assert!(walk(overlay.as_ref(), "/d/sub/file").is_err());
    assert!(walk(overlay.as_ref(), "/d/.wh..wh..opq").is_err());
}

#[test_case]
fn test_overlay_file_hides_lower_directory() {
    let (_, [first, second, _], overlay) = stacked();
    put(first.as_ref(), "/x", Some(b"file"));
    put(second.as_ref(), "/x/child", Some(b"hidden"));

    let x = walk(overlay.as_ref(), "/x").unwrap();
    assert_eq!(x.metadata().unwrap().file_type, FileType::RegularFile);
    assert_eq!(rename_contents(overlay.as_ref(), &x), b"file");
    assert!(walk(overlay.as_ref(), "/x/child").is_err());
    assert_eq!(listing(&overlay, "/"), names(&["x"]));
}

#[test_case]
fn test_overlay_create_and_remove_under_lower_whiteout() {
    let (upper, [first, second, _], overlay) = stacked();
    put(first.as_ref(), "/.wh.name", Some(b""));
    put(second.as_ref(), "/name", Some(b"old"));
    let root = overlay.root_node();

    assert_eq!(
        overlay.remove(&root, &"name".to_string()).unwrap_err().kind,
        FileSystemErrorKind::NotFound
    );
    let created = rename_file(overlay.as_ref(), &root, "name", b"new");
    assert_eq!(rename_contents(overlay.as_ref(), &created), b"new");
    overlay.remove(&root, &"name".to_string()).unwrap();
    assert!(walk(overlay.as_ref(), "/name").is_err());
    // The lower whiteout still hides the old file; upper needs none.
    assert!(walk(upper.as_ref(), "/.wh.name").is_err());
    assert_eq!(listing(&overlay, "/"), names(&[]));
}

#[test_case]
fn test_overlay_recreated_directory_does_not_merge_removed_contents() {
    let (upper, [first, _, _], overlay) = stacked();
    put(first.as_ref(), "/dir/old", Some(b"first"));
    put(first.as_ref(), "/a/b", Some(b"first"));
    let root = overlay.root_node();

    let dir = walk(overlay.as_ref(), "/dir").unwrap();
    overlay.remove(&dir, &"old".to_string()).unwrap();
    overlay.remove(&root, &"dir".to_string()).unwrap();
    assert!(walk(overlay.as_ref(), "/dir").is_err());
    overlay
        .create(&root, &"dir".to_string(), FileType::Directory, 0o755)
        .unwrap();
    assert_eq!(listing(&overlay, "/dir"), names(&[]));
    assert!(walk(upper.as_ref(), "/.wh.dir").is_err());
    assert!(walk(upper.as_ref(), "/dir/.wh..wh..opq").is_ok());

    // A whiteout below the root is replaced in its own directory.
    let a = walk(overlay.as_ref(), "/a").unwrap();
    overlay.remove(&a, &"b".to_string()).unwrap();
    assert!(walk(upper.as_ref(), "/a/.wh.b").is_ok());
    let b = rename_file(overlay.as_ref(), &a, "b", b"again");
    assert_eq!(rename_contents(overlay.as_ref(), &b), b"again");
    assert!(walk(upper.as_ref(), "/a/.wh.b").is_err());
}

#[test_case]
fn test_overlay_remove_directory_checks_merged_contents() {
    let (upper, [first, _, _], overlay) = stacked();
    put(first.as_ref(), "/full/file", Some(b"first"));
    put(first.as_ref(), "/both/gone", Some(b"first"));
    put(upper.as_ref(), "/both/.wh.gone", Some(b""));
    let root = overlay.root_node();

    assert_eq!(
        overlay.remove(&root, &"full".to_string()).unwrap_err().kind,
        FileSystemErrorKind::DirectoryNotEmpty
    );
    assert!(walk(overlay.as_ref(), "/full/file").is_ok());
    // Empty as merged, though upper holds a whiteout in it.
    overlay.remove(&root, &"both".to_string()).unwrap();
    assert!(walk(overlay.as_ref(), "/both").is_err());
    assert!(walk(upper.as_ref(), "/both").is_err());
    assert!(walk(upper.as_ref(), "/.wh.both").is_ok());
}

#[test_case]
fn test_overlay_refuses_whiteout_names() {
    let (_, _, overlay) = stacked();
    let root = overlay.root_node();
    assert_eq!(
        overlay
            .create(&root, &".wh.x".to_string(), FileType::RegularFile, 0o644)
            .unwrap_err()
            .kind,
        FileSystemErrorKind::InvalidPath
    );
}

#[test_case]
fn test_overlay_rename_commits_upper_symbolic_links() {
    let (upper, _lower, overlay) = rename_fixture();
    let root = overlay.root_node();
    let upper_root = upper.root_node();
    let link = |name: &str, target: &str| {
        overlay
            .create(
                &root,
                &name.to_string(),
                FileType::SymbolicLink(target.to_string()),
                0o777,
            )
            .unwrap()
    };
    let staged = link(".apk.staged", "libz.so.1.3");
    overlay
        .rename(
            &root,
            &".apk.staged".to_string(),
            &root,
            &"libz.so.1".to_string(),
        )
        .unwrap();
    let committed = overlay.lookup(&root, &"libz.so.1".to_string()).unwrap();
    assert_eq!(committed.id(), staged.id());
    assert_eq!(
        committed.metadata().unwrap().file_type,
        FileType::SymbolicLink("libz.so.1.3".to_string())
    );
    assert!(
        upper
            .lookup(&upper_root, &".apk.staged".to_string())
            .is_err()
    );

    // A link replaces an existing link, and a file replaces a link.
    link(".apk.next", "libz.so.1.4");
    overlay
        .rename(
            &root,
            &".apk.next".to_string(),
            &root,
            &"libz.so.1".to_string(),
        )
        .unwrap();
    assert_eq!(
        overlay
            .lookup(&root, &"libz.so.1".to_string())
            .unwrap()
            .metadata()
            .unwrap()
            .file_type,
        FileType::SymbolicLink("libz.so.1.4".to_string())
    );
    rename_file(overlay.as_ref(), &root, ".apk.file", b"file");
    overlay
        .rename(
            &root,
            &".apk.file".to_string(),
            &root,
            &"libz.so.1".to_string(),
        )
        .unwrap();
    let file = overlay.lookup(&root, &"libz.so.1".to_string()).unwrap();
    assert_eq!(rename_contents(overlay.as_ref(), &file), b"file");
}

#[test_case]
fn test_overlay_set_times_reaches_upper_and_copies_up_lower_files() {
    let (upper, lower, overlay) = rename_fixture();
    let root = overlay.root_node();
    let stamp = |node: &Arc<dyn crate::fs::VfsNode>| {
        node.set_times(crate::fs::FileTimeUpdate {
            accessed: None,
            modified: Some(1_700_000_000),
        })
        .unwrap();
        node.metadata().unwrap().modified_time
    };
    let staged = rename_file(overlay.as_ref(), &root, "staged", b"upper");
    assert_eq!(stamp(&staged), 1_700_000_000);

    rename_file(lower.as_ref(), &lower.root_node(), "below", b"lower");
    let below = overlay.lookup(&root, &"below".to_string()).unwrap();
    assert_eq!(stamp(&below), 1_700_000_000);
    let copied = upper
        .lookup(&upper.root_node(), &"below".to_string())
        .unwrap();
    assert_eq!(copied.metadata().unwrap().modified_time, 1_700_000_000);
    let original = lower
        .lookup(&lower.root_node(), &"below".to_string())
        .unwrap();
    assert_ne!(original.metadata().unwrap().modified_time, 1_700_000_000);
}

#[test_case]
fn test_overlay_hard_links_a_lower_file_through_its_upper_copy() {
    let (upper, lower, overlay) = rename_fixture();
    let lower_dir = lower
        .create(
            &lower.root_node(),
            &"bin".into(),
            FileType::Directory,
            0o755,
        )
        .unwrap();
    rename_file(lower.as_ref(), &lower_dir, "ld.bfd", b"linker");
    let dir = overlay.lookup(&overlay.root_node(), &"bin".into()).unwrap();
    let target = overlay.lookup(&dir, &"ld.bfd".into()).unwrap();

    let link = overlay
        .create_hardlink(&dir, &"ld".into(), &target)
        .unwrap();
    assert_eq!(rename_contents(overlay.as_ref(), &link), b"linker");

    // Both names now refer to one upper inode: a write through one shows
    // through the other, and the lower file is untouched.
    let file = overlay.open(&link, 2).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    assert_eq!(file.write(b"LINKER").unwrap(), 6);
    let target = overlay.lookup(&dir, &"ld.bfd".into()).unwrap();
    assert_eq!(rename_contents(overlay.as_ref(), &target), b"LINKER");
    let lower_target = lower.lookup(&lower_dir, &"ld.bfd".into()).unwrap();
    assert_eq!(rename_contents(lower.as_ref(), &lower_target), b"linker");
    let upper_dir = upper.lookup(&upper.root_node(), &"bin".into()).unwrap();
    assert_eq!(
        upper
            .lookup(&upper_dir, &"ld".into())
            .unwrap()
            .metadata()
            .unwrap()
            .file_id,
        upper
            .lookup(&upper_dir, &"ld.bfd".into())
            .unwrap()
            .metadata()
            .unwrap()
            .file_id
    );

    // The overlay shows both names as one inode.
    let ld = overlay.lookup(&dir, &"ld".into()).unwrap();
    assert_eq!(
        ld.metadata().unwrap().file_id,
        target.metadata().unwrap().file_id
    );

    // A linked upper file can be renamed, as archive extraction does.
    let staged = rename_file(overlay.as_ref(), &dir, "as.tmp", b"assembler");
    overlay
        .create_hardlink(&dir, &"gas.tmp".into(), &staged)
        .unwrap();
    overlay
        .rename(&dir, &"as.tmp".into(), &dir, &"as".into())
        .unwrap();
    let moved = overlay.lookup(&dir, &"as".into()).unwrap();
    let other = overlay.lookup(&dir, &"gas.tmp".into()).unwrap();
    assert_eq!(rename_contents(overlay.as_ref(), &moved), b"assembler");
    assert_eq!(
        moved.metadata().unwrap().file_id,
        other.metadata().unwrap().file_id
    );

    // A name taken in the merged view is refused, as are directories.
    assert_eq!(
        overlay
            .create_hardlink(&dir, &"ld.bfd".into(), &target)
            .unwrap_err()
            .kind,
        FileSystemErrorKind::AlreadyExists
    );
    assert!(
        overlay
            .create_hardlink(&overlay.root_node(), &"bin2".into(), &dir)
            .is_err()
    );
}

#[test_case]
fn test_overlay_directory_read_survives_removing_entries_while_reading() {
    use crate::fs::DirectoryEntry;

    // `rm -rf` reads a directory and removes each entry as it goes; no entry
    // may be skipped because earlier ones went away.
    let lower: Arc<dyn FileSystemOperations> = TmpFS::new(0);
    let upper: Arc<dyn FileSystemOperations> = TmpFS::new(0);
    for i in 0..20 {
        lower
            .create(
                &lower.root_node(),
                &alloc::format!("lower{i}"),
                FileType::RegularFile,
                0o644,
            )
            .unwrap();
        upper
            .create(
                &upper.root_node(),
                &alloc::format!("upper{i}"),
                FileType::RegularFile,
                0o644,
            )
            .unwrap();
    }
    let (upper_mount, upper_entry) = make_mount_and_entry(upper.clone());
    let (lower_mount, lower_entry) = make_mount_and_entry(lower.clone());
    let overlay = OverlayFS::new(
        Some((upper_mount, upper_entry)),
        vec![(lower_mount, lower_entry)],
        "test_overlay".to_string(),
    )
    .unwrap();
    let root = overlay.root_node();
    let directory = overlay.open(&root, 0).unwrap();
    let mut removed = 0;
    loop {
        let mut buffer = vec![0u8; 512];
        if directory.read(&mut buffer).unwrap() == 0 {
            break;
        }
        let entry = unsafe { core::ptr::read_unaligned(buffer.as_ptr().cast::<DirectoryEntry>()) };
        let name = core::str::from_utf8(&entry.name[..entry.name_len as usize])
            .unwrap()
            .to_string();
        if name != "." && name != ".." {
            overlay.remove(&root, &name).unwrap();
            removed += 1;
        }
    }
    assert_eq!(removed, 40);
    assert!(
        overlay
            .readdir(&root)
            .unwrap()
            .iter()
            .all(|e| e.name == "." || e.name == "..")
    );
}

#[test_case]
fn test_overlay_and_its_upper_layer_are_freed_with_the_last_reference() {
    let (upper, lower, overlay) = rename_fixture();
    let upper_weak = Arc::downgrade(&upper);
    drop(upper);
    drop(lower);
    // Use the root as a mount would, then let every reference go.
    let root = overlay.root_node();
    assert!(root.filesystem().and_then(|fs| fs.upgrade()).is_some());
    drop(root);
    let weak = Arc::downgrade(&overlay);
    drop(overlay);
    assert!(weak.upgrade().is_none());
    assert!(upper_weak.upgrade().is_none());
}
