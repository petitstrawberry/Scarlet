//! Filesystem views and per-process filesystem contexts.

use crate::shield::access::{self, EXECUTE, READ, WRITE};
use crate::sync::{IrqRwSpinLock, Mutex, MutexGuard, Once};
use alloc::{
    collections::VecDeque,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};

use crate::fs::{DeviceFileInfo, FileMetadata, FileSystemError, FileSystemErrorKind, FileType};
use crate::object::KernelObject;

use super::{
    core::{DirectoryEntryInternal, FileSystemOperations, VfsEntry},
    mount_tree::{MountPoint, MountRestrictions, MountTree, VfsEntryRef, VfsManagerId, VfsResult},
};

/// Filesystem ID type
pub type FSId = u64;

const O_CREAT: u32 = 0x40;
const O_EXCL: u32 = 0x80;
const O_ACCMODE: u32 = 0x3;
const O_TRUNC: u32 = 0x200;
const O_APPEND: u32 = 0x400;
const O_DIRECTORY: u32 = 0x10000;
const O_NOFOLLOW: u32 = 0x20000;
const O_CLOEXEC: u32 = 0x80000;

// Filesystems can be shared by independent mount namespaces, so a per-manager
// lock would not exclude their create/unlink/rename operations. This sleepable
// lock covers VFS namespace mutations through opening the newly created node.
// All opens participate so lookup and driver-open cannot straddle unlink and
// inode reuse. Write-mode opens can additionally create OverlayFS entries.
// Drivers that pin immutable node identities can release it before open callbacks.
// Other driver callbacks and delegating helpers must not reacquire it.
static NAMESPACE_MUTATIONS: Mutex<()> = Mutex::new(());

struct NamespaceGuard {
    // Rust drops fields in declaration order. Unlock before releasing the
    // teardown reservation.
    _lock: MutexGuard<'static, ()>,
    _transaction: Option<crate::task::KernelTransaction>,
    /// Whether the holder changes what paths resolve to.
    changes: bool,
}

impl Drop for NamespaceGuard {
    fn drop(&mut self) {
        // Still under the lock: a resolution cached before this is stale.
        if self.changes {
            namespace_changed();
        }
    }
}

/// A 64-bit generation counter. Targets without 64-bit atomics (RV32)
/// keep it under an IRQ-safe lock instead.
struct Generation {
    #[cfg(target_has_atomic = "64")]
    value: core::sync::atomic::AtomicU64,
    #[cfg(not(target_has_atomic = "64"))]
    value: crate::sync::IrqSpinLock<u64>,
}

impl Generation {
    const fn new() -> Self {
        Self {
            #[cfg(target_has_atomic = "64")]
            value: core::sync::atomic::AtomicU64::new(1),
            #[cfg(not(target_has_atomic = "64"))]
            value: crate::sync::IrqSpinLock::new(1),
        }
    }

    fn get(&self) -> u64 {
        #[cfg(target_has_atomic = "64")]
        return self.value.load(core::sync::atomic::Ordering::Acquire);
        #[cfg(not(target_has_atomic = "64"))]
        return *self.value.lock();
    }

    fn advance(&self) {
        #[cfg(target_has_atomic = "64")]
        self.value
            .fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        #[cfg(not(target_has_atomic = "64"))]
        {
            let mut value = self.value.lock();
            *value = value.wrapping_add(1);
        }
    }
}

/// Advanced after every change to what a path can resolve to: entries
/// created, removed, linked or renamed, and mounts. Caches of resolution
/// results compare it to know they are current.
static NAMESPACE_GENERATION: Generation = Generation::new();

/// The current namespace generation; read it before resolving, and keep a
/// result only under that generation.
pub(crate) fn namespace_generation() -> u64 {
    NAMESPACE_GENERATION.get()
}

/// Note a change to what paths resolve to.
pub(crate) fn namespace_changed() {
    NAMESPACE_GENERATION.advance();
}

/// Advanced after every mount and unmount, which can change what a path
/// resolves to in any filesystem crossing that mount point.
static MOUNT_GENERATION: Generation = Generation::new();

pub(crate) fn mount_generation() -> u64 {
    MOUNT_GENERATION.get()
}

/// Note a mount or unmount; also a namespace change.
pub(crate) fn mounts_changed() {
    MOUNT_GENERATION.advance();
    namespace_changed();
}

/// Held across a filesystem operation that may create, remove, link or rename
/// an entry: whichever way the operation returns, it advances the namespace
/// generation afterwards. Drivers call each other directly (an overlay on its
/// layers), so the operations themselves, not only the VFS, must note it.
pub(crate) struct NamespaceChange;

impl Drop for NamespaceChange {
    fn drop(&mut self) {
        namespace_changed();
    }
}

/// [`lock_namespace_mutations`] for an operation that creates, removes,
/// links or renames entries.
fn lock_namespace_changes() -> Result<NamespaceGuard, FileSystemError> {
    let mut guard = lock_namespace_mutations()?;
    guard.changes = true;
    Ok(guard)
}

fn lock_namespace_mutations() -> Result<NamespaceGuard, FileSystemError> {
    // Group exit must let the owner drop the namespace lock even when it
    // suspended in a filesystem operation on another thread's kernel stack.
    let transaction = crate::task::kernel_transaction()
        .map_err(|error| vfs_error(FileSystemErrorKind::Busy, error))?;
    if let Some(lock) = NAMESPACE_MUTATIONS.try_lock() {
        return Ok(NamespaceGuard {
            _lock: lock,
            _transaction: transaction,
            changes: false,
        });
    }
    // Some kernel callers retain an IRQ/preemption guard. They must not sleep
    // behind an I/O operation; report contention instead of deadlocking/panicking.
    if !crate::sync::preemptible() {
        return Err(vfs_error(
            FileSystemErrorKind::Busy,
            "VFS namespace mutation would block with preemption disabled",
        ));
    }
    Ok(NamespaceGuard {
        _lock: NAMESPACE_MUTATIONS.lock(),
        _transaction: transaction,
        changes: false,
    })
}

/// Path resolution options for VFS operations
#[derive(Debug, Clone)]
pub struct PathResolutionOptions {
    /// Don't follow symbolic links in the final component (like lstat behavior)
    pub no_follow: bool,
}

impl PathResolutionOptions {
    /// Create options with no_follow flag set (don't follow final symlink)
    pub fn no_follow() -> Self {
        Self { no_follow: true }
    }
}

impl Default for PathResolutionOptions {
    fn default() -> Self {
        Self { no_follow: false }
    }
}

// Helper function to create FileSystemError
fn vfs_error(kind: FileSystemErrorKind, message: &str) -> FileSystemError {
    FileSystemError::new(kind, message)
}

/// A shared filesystem view. Working directories do not belong to the view.
pub struct VfsView {
    pub id: VfsManagerId,
    pub mount_tree: Arc<MountTree>,
    pub mounted_filesystems: Arc<IrqRwSpinLock<Vec<Arc<dyn FileSystemOperations>>>>,
    /// Non-owning construction dependencies used to reject backing-view cycles.
    pub(crate) dependencies: IrqRwSpinLock<Vec<alloc::sync::Weak<VfsView>>>,
}

/// A process filesystem context. CLONE_FS explicitly shares this whole object;
/// ordinary fork shares only its view and copies its working directory.
pub struct VfsManager {
    view: Arc<VfsView>,
    pub cwd: IrqRwSpinLock<Option<(Arc<VfsEntry>, Arc<MountPoint>)>>,
}

impl core::ops::Deref for VfsManager {
    type Target = VfsView;

    fn deref(&self) -> &VfsView {
        &self.view
    }
}

static GLOBAL_VFS_MANAGER: Once<Arc<VfsManager>> = Once::new();

impl VfsManager {
    /// Create a new VFS manager instance with a dummy root
    pub fn new() -> Self {
        // Create a dummy root filesystem for initialization
        use super::drivers::tmpfs::TmpFS;
        let root_fs: Arc<dyn FileSystemOperations> = TmpFS::new(0); // 0 = unlimited memory
        let root_node = root_fs.root_node();
        let dummy_root_entry = VfsEntry::new(None, "/".to_string(), root_node);

        let mount_tree = Arc::new(MountTree::new(dummy_root_entry.clone(), root_fs.clone()));

        Self {
            view: Arc::new(VfsView {
                id: VfsManagerId::new(),
                mount_tree,
                mounted_filesystems: Arc::new(IrqRwSpinLock::new(vec![root_fs.clone()])),
                dependencies: IrqRwSpinLock::new(Vec::new()),
            }),
            cwd: IrqRwSpinLock::new(None),
        }
    }

    /// Create a new VFS manager instance with a specified root filesystem
    pub fn new_with_root(root_fs: Arc<dyn FileSystemOperations>) -> Self {
        let root_node = root_fs.root_node();
        let dummy_root_entry = VfsEntry::new(None, "/".to_string(), root_node);
        let mount_tree = Arc::new(MountTree::new(dummy_root_entry.clone(), root_fs.clone()));
        Self {
            view: Arc::new(VfsView {
                id: VfsManagerId::new(),
                mount_tree,
                mounted_filesystems: Arc::new(IrqRwSpinLock::new(vec![root_fs.clone()])),
                dependencies: IrqRwSpinLock::new(Vec::new()),
            }),
            cwd: IrqRwSpinLock::new(None),
        }
    }

    /// Create a new VFS manager sharing the same mount namespace as `source`,
    /// while copying filesystem context such as the current working directory.
    pub fn clone_with_shared_mount_namespace(source: &Arc<VfsManager>) -> Arc<VfsManager> {
        Arc::new(Self {
            view: source.view.clone(),
            cwd: IrqRwSpinLock::new(source.cwd.read().clone()),
        })
    }

    pub fn view(&self) -> Arc<VfsView> {
        self.view.clone()
    }

    /// Create a fresh filesystem context at the root of an existing view.
    pub fn from_view(view: Arc<VfsView>) -> Arc<Self> {
        let root = view.mount_tree.root_mount.read().clone();
        let cwd = (root.root.clone(), root);
        Arc::new(Self {
            view,
            cwd: IrqRwSpinLock::new(Some(cwd)),
        })
    }

    /// Mount a filesystem at the specified path
    ///
    /// This will mount the given filesystem at the specified mount point.
    /// If the mount point is "/", it will replace the root filesystem.
    ///
    /// # Arguments
    /// * `filesystem` - The filesystem to mount.
    /// * `mount_point_str` - The path where the filesystem should be mounted.
    /// * `flags` - Flags for the mount operation (e.g., read-only).
    ///
    /// # Errors
    /// Returns an error if the mount point is invalid, the filesystem cannot be mounted,
    /// or if the mount operation fails.
    ///
    pub fn mount(
        &self,
        filesystem: Arc<dyn FileSystemOperations>,
        mount_point_str: &str,
        flags: u32,
    ) -> Result<(), FileSystemError> {
        let restrictions = super::mount_tree::MountRestrictions::from_bits(flags)?;
        let mut topology = super::propagation::transaction()?;
        if mount_point_str == "/" {
            // Remove the existing root FS from the list
            let old_root_fs = self
                .mount_tree
                .root_mount
                .read()
                .root
                .node()
                .filesystem()
                .and_then(|w| w.upgrade());
            if let Some(old_fs) = old_root_fs {
                let old_ptr = Arc::as_ptr(&old_fs) as *const () as usize;
                self.mounted_filesystems
                    .write()
                    .retain(|fs| Arc::as_ptr(fs) as *const () as usize != old_ptr);
            }
            // Set the new root
            let new_root_node = filesystem.root_node();
            let new_root_entry = VfsEntry::new(None, "/".to_string(), new_root_node);
            let new_root_mount = MountPoint::new_regular_restricted(
                "/".to_string(),
                new_root_entry,
                filesystem.clone(),
                restrictions,
            );
            topology.forget_tree(&self.mount_tree.root_mount.read());
            self.mount_tree.replace_root(new_root_mount);
            // Push the new FS
            self.mounted_filesystems.write().push(filesystem.clone());
            return Ok(());
        }
        let (target_entry, target_mount_point) = self.resolve_path(mount_point_str)?;
        if !target_entry.node().is_directory()? {
            return Err(vfs_error(
                FileSystemErrorKind::NotADirectory,
                "Mount target must be a directory",
            ));
        }
        if Arc::ptr_eq(&target_entry, &target_mount_point.root)
            && target_mount_point.is_root_mount()
        {
            return Err(vfs_error(
                FileSystemErrorKind::NotSupported,
                "Cannot cover the View root through this operation",
            ));
        }
        let entry = VfsEntry::new(None, "/".to_string(), filesystem.root_node());
        let mount = MountPoint::new_regular_restricted(
            target_entry.name(),
            entry,
            filesystem.clone(),
            restrictions,
        );
        topology.publish(&target_mount_point, &target_entry, &mount, &self.view)?;
        self.mounted_filesystems.write().push(filesystem);
        Ok(())
    }

    /// Change only selected mounts. Fresh Views start private; namespace copies
    /// retain shared groups and downstream relationships explicitly configured here.
    pub fn set_mount_propagation(
        &self,
        path: &str,
        mode: super::propagation::Propagation,
        recursive: bool,
    ) -> Result<(), FileSystemError> {
        let mut topology = super::propagation::transaction()?;
        let (entry, mount) = self.resolve_path(path)?;
        if !Arc::ptr_eq(&entry, &mount.root) {
            return Err(vfs_error(
                FileSystemErrorKind::InvalidPath,
                "Propagation target must be a mount root",
            ));
        }
        topology.change(&mount, &self.view, mode, recursive);
        Ok(())
    }

    /// Enumerate only this view's mount tree, retaining mount identities and
    /// restrictions for an ABI adapter to format. Filesystem data is not read.
    pub fn mounted_paths(&self) -> Vec<(String, Arc<MountPoint>)> {
        let mut pending = alloc::vec![self.mount_tree.root_mount.read().clone()];
        let mut mounts = Vec::new();
        while let Some(mount) = pending.pop() {
            let children: Vec<_> = mount.children.read().values().cloned().collect();
            pending.extend(children);
            mounts.push((self.mount_tree.get_mount_absolute_path(&mount), mount));
        }
        mounts.sort_by(|a, b| a.0.cmp(&b.0));
        mounts
    }

    /// Unmount a mount point at the specified path
    ///
    /// This will remove the mount point from the mount tree and clean up any
    /// associated resources.
    ///
    /// # Arguments
    /// * `mount_point_str` - The path of the mount point to unmount.
    ///
    /// # Errors
    /// Returns an error if the mount point is not valid or if the unmount operation fails.
    ///
    pub fn unmount(&self, mount_point_str: &str) -> Result<(), FileSystemError> {
        let mut topology = super::propagation::transaction()?;
        let (entry, mount_point) = self.resolve_mount_point(mount_point_str)?;
        if !self.mount_tree.is_mount_point(&entry, &mount_point) {
            return Err(vfs_error(
                FileSystemErrorKind::InvalidPath,
                "Path is not a mount point",
            ));
        }
        let unmounted_mount = topology.detach(&mount_point, &entry, &self.view)?;
        // Identify the unmounted fs and remove it from the holding list
        // If mount_point is a bind mount, we do not remove the filesystem
        if !unmounted_mount.is_bind_mount() {
            if let Some(fs) = unmounted_mount.filesystem.clone().or_else(|| {
                unmounted_mount
                    .root
                    .node()
                    .filesystem()
                    .and_then(|w| w.upgrade())
            }) {
                let fs_ptr = Arc::as_ptr(&fs) as *const () as usize;
                self.mounted_filesystems
                    .write()
                    .retain(|fs| Arc::as_ptr(fs) as *const () as usize != fs_ptr);
            }
        }
        Ok(())
    }

    /// Bind mount a directory from source_path to target_path
    ///
    /// This will create a bind mount where the source directory is mounted
    /// at the target path.
    ///
    /// # Arguments
    /// * `source_path` - The path of the source directory to bind mount.
    /// * `target_path` - The path where the source directory should be mounted.
    ///
    /// # Errors
    /// Returns an error if the source is not a directory, the target is the View root,
    /// or if the source is not a valid directory.
    ///
    pub fn bind_mount(&self, source_path: &str, target_path: &str) -> Result<(), FileSystemError> {
        self.bind_mount_recursive(source_path, target_path, false)
    }
    pub fn bind_mount_recursive(
        &self,
        source_path: &str,
        target_path: &str,
        recursive: bool,
    ) -> Result<(), FileSystemError> {
        let added = MountRestrictions::default();
        let mut topology = super::propagation::transaction()?;
        // Resolve the target mount point
        let (target_entry, target_mount_point) = self.resolve_path(target_path)?;
        // Resolve the source entry
        let (source_entry, source_mount_point) = self.resolve_path(source_path)?;
        // Check if source is a valid entry
        if !source_entry.node().is_directory()? {
            return Err(vfs_error(
                FileSystemErrorKind::NotADirectory,
                "Source path must be a directory",
            ));
        }
        // Check if source is a directory (bind mounts only support directories)
        if !source_entry.node().is_directory()? {
            return Err(vfs_error(
                FileSystemErrorKind::NotADirectory,
                "Source path must be a directory",
            ));
        }
        // Create the bind mount entry
        self.bind_mount_entry(
            &mut topology,
            recursive,
            added,
            source_entry,
            source_mount_point,
            target_entry,
            target_mount_point,
        )
    }

    /// Bind mount a directory from another VFS instance
    ///
    /// This will create a bind mount where the source directory from another VFS
    /// is mounted at the target path in this VFS.
    ///
    /// # Arguments
    /// * `source_vfs` - The source VFS instance containing the directory to bind
    /// * `source_path` - The path of the source directory in the source VFS.
    /// * `target_path` - The path where the source directory should be mounted in this
    /// VFS.
    ///
    /// # Errors
    /// Returns an error if the source path does not exist, the target is the View root,
    /// or if the source is not a valid directory.
    ///
    pub fn bind_mount_from(
        &self,
        source_vfs: &Arc<VfsManager>,
        source_path: &str,
        target_path: &str,
    ) -> Result<(), FileSystemError> {
        self.bind_mount_from_recursive(source_vfs, source_path, target_path, false)
    }
    pub fn bind_mount_from_recursive(
        &self,
        source_vfs: &Arc<VfsManager>,
        source_path: &str,
        target_path: &str,
        recursive: bool,
    ) -> Result<(), FileSystemError> {
        self.bind_mount_from_restricted(
            source_vfs,
            source_path,
            target_path,
            recursive,
            MountRestrictions::default(),
        )
    }

    /// Bind as `bind_mount_from_recursive` does, adding `added` to the
    /// restrictions of every mount the bind makes visible.
    pub fn bind_mount_from_restricted(
        &self,
        source_vfs: &Arc<VfsManager>,
        source_path: &str,
        target_path: &str,
        recursive: bool,
        added: MountRestrictions,
    ) -> Result<(), FileSystemError> {
        let mut topology = super::propagation::transaction()?;
        // Resolve the source and target paths
        let (source_entry, source_mount_point) = source_vfs.resolve_path(source_path)?;
        let (target_entry, target_mount_point) = self.resolve_path(target_path)?;

        // Create the bind mount entry
        self.bind_mount_entry(
            &mut topology,
            recursive,
            added,
            source_entry,
            source_mount_point,
            target_entry,
            target_mount_point,
        )
    }

    pub(crate) fn bind_mount_from_entry(
        &self,
        source_entry: Arc<VfsEntry>,
        source_mount_point: Arc<MountPoint>,
        target_path: &str,
    ) -> Result<(), FileSystemError> {
        let mut topology = super::propagation::transaction()?;
        let (target_entry, target_mount_point) = self.resolve_path(target_path)?;
        self.bind_mount_entry(
            &mut topology,
            false,
            MountRestrictions::default(),
            source_entry,
            source_mount_point,
            target_entry,
            target_mount_point,
        )
    }

    /// Copy mount objects and parent links, sharing filesystem nodes/data only.
    /// This also works for bind sources outside the source namespace. Replaying
    /// path-based mounts would lose those sources and could mutate filesystem data.
    pub fn clone_mount_namespace_deep(
        source: &Arc<VfsManager>,
    ) -> Result<Arc<VfsManager>, FileSystemError> {
        let mut topology = super::propagation::transaction()?;
        let new = Arc::new(Self::new());
        let root = source.mount_tree.root_mount.read().clone();
        let root = topology.copy_tree(&root, &new.view, true, Default::default(), 0)?;
        new.mount_tree.replace_root(root);
        *new.mounted_filesystems.write() = source.mounted_filesystems.read().clone();
        *new.dependencies.write() = source.dependencies.read().clone();
        new.set_cwd_by_path(&source.get_cwd_path())?;
        Ok(new)
    }

    /// Build an independent view rooted at a directory from a supplied view.
    /// Child mounts are not recursive; callers explicitly select shared mounts.
    pub fn view_rooted_at(
        source: &Arc<VfsManager>,
        path: &str,
    ) -> Result<Arc<VfsManager>, FileSystemError> {
        let (entry, mount) = source.resolve_path(path)?;
        Self::view_rooted_at_entry(source, entry, &mount, MountRestrictions::default())
    }

    /// Make a view whose root is an already resolved directory, without
    /// recursive bind mounts. `source` supplies the filesystems the view
    /// keeps alive.
    pub fn view_rooted_at_entry(
        source: &Arc<VfsManager>,
        entry: Arc<VfsEntry>,
        mount: &Arc<MountPoint>,
        added: MountRestrictions,
    ) -> Result<Arc<VfsManager>, FileSystemError> {
        if entry.node().metadata()?.file_type != FileType::Directory {
            return Err(vfs_error(
                FileSystemErrorKind::NotADirectory,
                "view root must be a directory",
            ));
        }
        let new = Arc::new(Self::new());
        new.mount_tree.replace_root(MountPoint::new_bind(
            "/".to_string(),
            entry,
            mount.restrictions.with(added),
        ));
        *new.mounted_filesystems.write() = source.mounted_filesystems.read().clone();
        new.set_cwd_by_path("/")?;
        Ok(new)
    }

    /// Create a bind mount from source_entry to target_entry
    fn bind_mount_entry(
        &self,
        topology: &mut super::propagation::Topology,
        recursive: bool,
        added: MountRestrictions,
        source_entry: Arc<VfsEntry>,
        source_mount_point: Arc<MountPoint>,
        target_entry: Arc<VfsEntry>,
        target_mount_point: Arc<MountPoint>,
    ) -> Result<(), FileSystemError> {
        if !source_entry.node().is_directory()? || !target_entry.node().is_directory()? {
            return Err(vfs_error(
                FileSystemErrorKind::NotADirectory,
                "Bind requires directories",
            ));
        }
        if Arc::ptr_eq(&target_entry, &target_mount_point.root)
            && target_mount_point.is_root_mount()
        {
            return Err(vfs_error(
                FileSystemErrorKind::NotSupported,
                "Cannot cover the View root through this operation",
            ));
        }
        let bind_mount = MountPoint::new_bind(
            target_entry.name(),
            source_entry.clone(),
            source_mount_point.restrictions.with(added),
        );
        if recursive {
            let children: Vec<_> = source_mount_point
                .children
                .read()
                .values()
                .cloned()
                .collect();
            for child in children {
                let entry = child.parent_entry.read().clone().ok_or_else(|| {
                    vfs_error(FileSystemErrorKind::InvalidPath, "Orphan bind source mount")
                })?;
                if super::propagation::Topology::contains_entry(&source_entry, &entry) {
                    let copy = topology.copy_tree(&child, &self.view, true, added, 0)?;
                    bind_mount.add_child(&entry, copy)?;
                }
            }
        }
        // Set parent/parent_entry
        *bind_mount.parent.write() = Some(Arc::downgrade(&target_mount_point));
        *bind_mount.parent_entry.write() = Some(target_entry.clone());
        // NOTE: Do not clone mount-children from the source mount point.
        // Cloning `MountPoint` children across VFS instances leaves their `parent` weak refs
        // pointing at the source tree, which can later be dropped (e.g. during pivot_root),
        // producing orphan mounts and panics in mount-tree traversal.
        // Nodes refer weakly to their filesystem. The destination view must
        // retain the backing filesystem after the source view handle is closed.
        if let Some(fs) = bind_mount
            .root
            .node()
            .filesystem()
            .and_then(|fs| fs.upgrade())
        {
            let mut mounted = self.mounted_filesystems.write();
            if !mounted.iter().any(|old| Arc::ptr_eq(old, &fs)) {
                mounted.push(fs);
            }
        }
        topology.inherit(&source_mount_point, &bind_mount, &self.view);
        topology.publish(&target_mount_point, &target_entry, &bind_mount, &self.view)
    }

    pub(crate) fn check_device_open(
        mount: &MountPoint,
        file_type: &FileType,
    ) -> Result<(), FileSystemError> {
        if !mount.restrictions.allows_devices()
            && matches!(
                file_type,
                FileType::CharDevice(_) | FileType::BlockDevice(_)
            )
        {
            return Err(vfs_error(
                FileSystemErrorKind::PermissionDenied,
                "Devices disabled on mount",
            ));
        }
        Ok(())
    }

    /// Open a file at the specified path
    ///
    /// This will resolve the path using the MountTreeV2 and open the file
    /// using the filesystem associated with the resolved VfsEntry.
    /// With `O_CREAT | O_EXCL`, it instead creates a new regular file and opens
    /// that node while excluding VFS create/remove/link/rename operations across
    /// mount namespaces. Existing final components, including dangling symlinks,
    /// are rejected rather than followed. Creation is not rolled back if open fails.
    ///
    /// # Arguments
    /// * `path` - The path of the file to open.
    /// * `flags` - File access flags, optionally `O_CREAT | O_EXCL` for exclusive
    ///   creation. `O_CREAT` alone retains the existing open-only behavior.
    ///
    /// # Returns
    /// An owning file object with its VFS entry and mount retained.
    ///
    /// # Errors
    /// Returns an error if the path does not exist, is not a file, or if
    /// the filesystem cannot be resolved.
    /// Exclusive creation also rejects existing entries, invalid final names,
    /// creation failures, and namespace contention in non-preemptible context.
    /// All opens report `Busy` on that contention, since lookup and driver open
    /// must not straddle unlink/inode reuse. Reads and writes on open handles do not
    /// acquire this namespace lock.
    ///
    pub fn open(&self, path: &str, flags: u32) -> Result<KernelObject, FileSystemError> {
        let access = access::open_access(flags)?;
        if flags & (O_CREAT | O_EXCL) == (O_CREAT | O_EXCL) {
            return self.create_new_and_open(path, flags);
        }
        self.open_existing(path, flags, access)
    }

    /// The returned readable description is private to the image loader.
    pub(crate) fn open_executable(&self, path: &str) -> Result<KernelObject, FileSystemError> {
        self.open_existing(path, 0, EXECUTE)
    }

    fn open_existing(
        &self,
        path: &str,
        flags: u32,
        access: u32,
    ) -> Result<KernelObject, FileSystemError> {
        let mut namespace_guard = Some(lock_namespace_mutations()?);
        // Use MountTreeV2 to resolve filesystem and relative path, then open
        let (entry, mount_point) = self.resolve_path(path)?;
        let node = entry.node();
        let grant = access::FileGrant::acquire(node.as_ref(), access)?;
        let file_type = node.file_type()?;
        Self::check_device_open(&mount_point, &file_type)?;
        Self::check_write_open(&mount_point, &file_type, flags)?;
        let filesystem = node.filesystem().and_then(|w| w.upgrade()).ok_or_else(|| {
            FileSystemError::new(FileSystemErrorKind::NotSupported, "No filesystem reference")
        })?;

        // Get the underlying FileSystem implementation
        if !filesystem.open_requires_namespace_lock() {
            drop(namespace_guard.take());
        }
        let inner_file_obj = filesystem.open(&node, flags)?;

        // Wrap with VFS-layer information
        let vfs_file_obj = super::core::VfsFileObject::new(
            inner_file_obj,
            entry,
            mount_point,
            path.to_string(),
            flags,
            grant,
        );

        Ok(KernelObject::File(Arc::new(vfs_file_obj)))
    }

    /// Open using the native `openat` contract, without changing legacy `open`.
    ///
    /// Relative paths retain the supplied directory (or cwd) as their anchor;
    /// absolute paths ignore it. Creation, overlay copy-up and truncation share
    /// one namespace mutation guard. Creation is not rolled back if open fails.
    pub fn open_at(
        &self,
        base: Option<(&Arc<VfsEntry>, &Arc<MountPoint>)>,
        path: &str,
        flags: u32,
        mode: u32,
    ) -> Result<KernelObject, FileSystemError> {
        let supported = O_ACCMODE
            | O_CREAT
            | O_EXCL
            | O_TRUNC
            | O_APPEND
            | O_DIRECTORY
            | O_NOFOLLOW
            | O_CLOEXEC;
        if flags & !supported != 0
            || flags & O_ACCMODE == O_ACCMODE
            || (flags & O_TRUNC != 0 && flags & O_ACCMODE == 0)
        {
            return Err(vfs_error(
                FileSystemErrorKind::InvalidOperation,
                "Invalid open flags",
            ));
        }
        self.open_at_with_driver_flags(base, path, flags, mode)
    }

    /// ABI adapters translate flag values and validate ABI-specific options.
    pub(crate) fn open_at_with_driver_flags(
        &self,
        base: Option<(&Arc<VfsEntry>, &Arc<MountPoint>)>,
        path: &str,
        flags: u32,
        mode: u32,
    ) -> Result<KernelObject, FileSystemError> {
        let access = access::open_access(flags)?;
        if path.is_empty() {
            return Err(vfs_error(FileSystemErrorKind::NotFound, "Empty pathname"));
        }
        if path.as_bytes().contains(&0) {
            return Err(vfs_error(
                FileSystemErrorKind::InvalidPath,
                "NUL in pathname",
            ));
        }
        let mut namespace_guard = Some(lock_namespace_mutations()?);
        let (entry, mount_point, created) = self.resolve_open_at(base, path, flags, mode)?;
        let node = entry.node();
        let grant = match created {
            Some(grant) => grant,
            None => access::FileGrant::acquire(node.as_ref(), access)?,
        };
        let file_type = node.file_type()?;
        Self::check_device_open(&mount_point, &file_type)?;
        Self::check_write_open(&mount_point, &file_type, flags)?;
        if flags & O_DIRECTORY != 0 && file_type != FileType::Directory {
            return Err(vfs_error(
                FileSystemErrorKind::NotADirectory,
                "Directory required",
            ));
        }
        if file_type == FileType::Directory && flags & O_ACCMODE != 0 {
            return Err(vfs_error(
                FileSystemErrorKind::IsADirectory,
                "Cannot open directory for writing",
            ));
        }
        let filesystem = node.filesystem().and_then(|w| w.upgrade()).ok_or_else(|| {
            vfs_error(FileSystemErrorKind::NotSupported, "No filesystem reference")
        })?;
        if !filesystem.open_requires_namespace_lock() {
            drop(namespace_guard.take());
        }
        let inner = filesystem.open(&node, flags)?;
        if flags & O_APPEND != 0 && !inner.supports_append() {
            return Err(vfs_error(
                FileSystemErrorKind::NotSupported,
                "Filesystem does not support atomic append",
            ));
        }
        if flags & O_TRUNC != 0 && file_type == FileType::RegularFile {
            use crate::object::capability::StreamError;
            inner.truncate(0).map_err(|error| {
                let kind = match error {
                    StreamError::FileSystemError(error) => return error,
                    StreamError::PermissionDenied => FileSystemErrorKind::PermissionDenied,
                    StreamError::NotSupported => FileSystemErrorKind::NotSupported,
                    StreamError::InvalidArgument => FileSystemErrorKind::InvalidOperation,
                    StreamError::NoSpace => FileSystemErrorKind::NoSpace,
                    _ => FileSystemErrorKind::IoError,
                };
                vfs_error(kind, "Failed to truncate opened file")
            })?;
        }
        Ok(KernelObject::File(Arc::new(
            super::core::VfsFileObject::new(
                inner,
                entry,
                mount_point,
                path.to_string(),
                flags,
                grant,
            ),
        )))
    }

    /// Resolve each component with the existing mount walker. Keeping unresolved
    /// components lets O_CREAT create a dangling final symlink's target, while
    /// preserving symlink/.. semantics and one shared symlink traversal budget.
    /// The caller holds NAMESPACE_MUTATIONS; this helper must not reacquire it.
    fn resolve_open_at(
        &self,
        base: Option<(&Arc<VfsEntry>, &Arc<MountPoint>)>,
        path: &str,
        flags: u32,
        mode: u32,
    ) -> Result<(Arc<VfsEntry>, Arc<MountPoint>, Option<access::FileGrant>), FileSystemError> {
        let (mut entry, mut mount) = if path.starts_with('/') {
            self.resolve_path("/")?
        } else if let Some((entry, mount)) = base {
            (entry.clone(), mount.clone())
        } else {
            self.get_cwd().ok_or_else(|| {
                vfs_error(
                    FileSystemErrorKind::InvalidPath,
                    "Relative path requires cwd",
                )
            })?
        };
        if !entry.node().is_directory()? {
            return Err(vfs_error(
                FileSystemErrorKind::NotADirectory,
                "Open base is not a directory",
            ));
        }
        let mut pending: VecDeque<String> = path
            .split('/')
            .filter(|c| !c.is_empty())
            .map(String::from)
            .collect();
        let mut requires_directory = path.ends_with('/');
        let mut symlinks = 0;
        let exclusive = flags & (O_CREAT | O_EXCL) == (O_CREAT | O_EXCL);
        let no_follow = PathResolutionOptions::no_follow();
        while let Some(component) = pending.pop_front() {
            let final_component = pending.is_empty();
            if final_component && flags & O_CREAT != 0 && path.ends_with('/') {
                return Err(vfs_error(
                    FileSystemErrorKind::IsADirectory,
                    "Open cannot create a directory",
                ));
            }
            let found = self.resolve_path_from_with_options(&entry, &mount, &component, &no_follow);
            let (next, next_mount) = match found {
                Ok(found) => found,
                Err(error)
                    if error.kind == FileSystemErrorKind::NotFound
                        && final_component
                        && flags & O_CREAT != 0 =>
                {
                    if requires_directory || flags & O_DIRECTORY != 0 {
                        return Err(vfs_error(
                            FileSystemErrorKind::NotADirectory,
                            "Cannot create a directory with open",
                        ));
                    }
                    mount.check_writable()?;
                    let parent_node = entry.node();
                    let filesystem = parent_node
                        .filesystem()
                        .and_then(|w| w.upgrade())
                        .ok_or_else(|| {
                            vfs_error(FileSystemErrorKind::NotSupported, "No filesystem reference")
                        })?;
                    let (node, grant) = Self::create_child(
                        &filesystem,
                        &parent_node,
                        &component,
                        FileType::RegularFile,
                        mode & 0o7777,
                        access::open_access(flags)?,
                    )?;
                    let created =
                        VfsEntry::new(Some(Arc::downgrade(&entry)), component.clone(), node);
                    entry.add_child(component.clone(), created.clone());
                    super::notify::emit(
                        &parent_node,
                        super::notify::Kind::Created,
                        &component,
                        false,
                        0,
                    );
                    return Ok((created, mount, Some(grant)));
                }
                Err(error) => return Err(error),
            };
            if final_component && exclusive {
                return Err(vfs_error(
                    FileSystemErrorKind::AlreadyExists,
                    "File already exists",
                ));
            }
            if next.node().is_symlink()? {
                if final_component && flags & O_NOFOLLOW != 0 && !requires_directory {
                    return Err(vfs_error(
                        FileSystemErrorKind::TooManySymlinks,
                        "Final component is a symbolic link",
                    ));
                }
                symlinks += 1;
                if symlinks > 40 {
                    return Err(vfs_error(
                        FileSystemErrorKind::TooManySymlinks,
                        "Too many symbolic links",
                    ));
                }
                let target = next.node().read_link()?;
                if target.is_empty() {
                    return Err(vfs_error(
                        FileSystemErrorKind::NotFound,
                        "Empty symbolic link target",
                    ));
                }
                if final_component && target.ends_with('/') {
                    requires_directory = true;
                }
                if target.starts_with('/') {
                    (entry, mount) = self.resolve_path("/")?;
                }
                for component in target.split('/').filter(|c| !c.is_empty()).rev() {
                    pending.push_front(component.to_string());
                }
            } else {
                (entry, mount) = (next, next_mount);
            }
        }
        if exclusive {
            return Err(vfs_error(
                FileSystemErrorKind::AlreadyExists,
                "File already exists",
            ));
        }
        if requires_directory && !entry.node().is_directory()? {
            return Err(vfs_error(
                FileSystemErrorKind::NotADirectory,
                "Trailing slash requires a directory",
            ));
        }
        if requires_directory {
            access::check(entry.node().as_ref(), EXECUTE)?;
        }
        Ok((entry, mount, None))
    }

    fn create_new_and_open(&self, path: &str, flags: u32) -> Result<KernelObject, FileSystemError> {
        let mut namespace_guard = Some(lock_namespace_changes()?);
        if path.is_empty() || path.ends_with('/') {
            return Err(vfs_error(
                FileSystemErrorKind::InvalidPath,
                "Invalid new file path",
            ));
        }
        let (parent_path, filename) = self.split_parent_child(path)?;
        if filename == "." || filename == ".." {
            return Err(vfs_error(
                FileSystemErrorKind::AlreadyExists,
                "Directory already exists",
            ));
        }
        let (parent_entry, mount_point) = self.resolve_path(&parent_path)?;
        mount_point.check_writable()?;
        let parent_node = parent_entry.node();
        let filesystem = parent_node
            .filesystem()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| {
                vfs_error(FileSystemErrorKind::NotSupported, "No filesystem reference")
            })?;

        access::check(parent_node.as_ref(), EXECUTE)?;
        // Ask the driver directly rather than relying on a possibly unpopulated
        // entry cache. Lookup does not follow the final symlink, and also finds
        // files that exist only in an overlay's lower layer.
        match filesystem.lookup(&parent_node, &filename) {
            Ok(_) => {
                return Err(vfs_error(
                    FileSystemErrorKind::AlreadyExists,
                    "File already exists",
                ));
            }
            Err(error) if error.kind == FileSystemErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let (node, grant) = Self::create_child(
            &filesystem,
            &parent_node,
            &filename,
            FileType::RegularFile,
            0o644,
            access::open_access(flags)?,
        )?;
        let entry = VfsEntry::new(
            Some(Arc::downgrade(&parent_entry)),
            filename.clone(),
            node.clone(),
        );
        parent_entry.add_child(filename.clone(), entry.clone());
        super::notify::emit(
            &parent_node,
            super::notify::Kind::Created,
            &filename,
            false,
            0,
        );

        // Retain the created node; do not resolve the caller's path again.
        // The namespace guard also protects path-based overlay driver callbacks.
        if !filesystem.open_requires_namespace_lock() {
            drop(namespace_guard.take());
        }
        let inner = filesystem.open(&node, flags)?;
        let file = super::core::VfsFileObject::new(
            inner,
            entry,
            mount_point,
            path.to_string(),
            flags,
            grant,
        );
        Ok(KernelObject::File(Arc::new(file)))
    }

    /// Opening a stored file to change it needs a writable mount. Directories
    /// cannot be opened for writing at all; device, FIFO and socket nodes
    /// only name an endpoint stored elsewhere.
    fn check_write_open(
        mount: &MountPoint,
        file_type: &FileType,
        flags: u32,
    ) -> Result<(), FileSystemError> {
        if (flags & O_ACCMODE != 0 || flags & O_TRUNC != 0) && *file_type == FileType::RegularFile {
            mount.check_writable()?;
        }
        Ok(())
    }

    fn create_child(
        filesystem: &Arc<dyn FileSystemOperations>,
        parent_node: &Arc<dyn super::core::VfsNode>,
        name: &String,
        file_type: FileType,
        mode: u32,
        open_rights: u32,
    ) -> Result<(Arc<dyn super::core::VfsNode>, access::FileGrant), FileSystemError> {
        let (label, grant) =
            access::authorize_creation(parent_node.as_ref(), &file_type, open_rights)?;
        let node = filesystem.create_labeled(
            parent_node,
            name,
            file_type,
            access::InodeAccess::for_creation(mode),
            label.as_ref(),
            None,
        )?;
        Ok((node, grant))
    }

    pub fn chmod(&self, path: &str, mode: u32) -> Result<(), FileSystemError> {
        let _guard = lock_namespace_mutations()?;
        let (entry, mount) = self.resolve_path(path)?;
        mount.check_writable()?;
        entry.node().set_mode(mode)
    }

    /// Create a file at the specified path
    ///
    /// This will create a new file in the filesystem at the given path.
    ///
    /// # Arguments
    /// * `path` - The path where the file should be created.
    /// * `file_type` - The type of file to create (e.g., regular
    /// file, directory, etc.).
    ///
    /// # Errors
    /// Returns an error if the parent directory does not exist, the filesystem cannot be resolved,
    /// or if the file cannot be created.
    /// Returns `Busy` if namespace mutation would block with preemption disabled.
    ///
    pub fn create_file(&self, path: &str, file_type: FileType) -> Result<(), FileSystemError> {
        let mode = match file_type {
            FileType::Directory => 0o755,
            FileType::SymbolicLink(_) => 0o777,
            FileType::RegularFile => 0o644,
            _ => 0o666,
        };
        self.create_file_with_mode(path, file_type, mode)
    }

    pub fn create_file_with_mode(
        &self,
        path: &str,
        file_type: FileType,
        mode: u32,
    ) -> Result<(), FileSystemError> {
        self.create_node_with_mode(path, file_type, mode)
            .map(|_| ())
    }

    /// Create a file and return the node published at `path`.
    ///
    /// Callers that bind state to the new inode use the returned node instead
    /// of resolving `path` again, which a concurrent rename could redirect.
    pub fn create_node_with_mode(
        &self,
        path: &str,
        file_type: FileType,
        mode: u32,
    ) -> Result<Arc<dyn super::core::VfsNode>, FileSystemError> {
        let _namespace_guard = lock_namespace_changes()?;
        if path.starts_with('/') && path.trim_end_matches('/').is_empty() {
            return Err(vfs_error(
                FileSystemErrorKind::AlreadyExists,
                "The root directory exists",
            ));
        }
        // Split path into parent and filename
        let (parent_path, filename) = self.split_parent_child(path)?;

        // Resolve parent directory using MountTreeV2
        let (parent_entry, parent_mount) = self.resolve_path(&parent_path)?;
        let parent_node = parent_entry.node();
        if !parent_node.is_directory()? {
            return Err(vfs_error(
                FileSystemErrorKind::NotADirectory,
                "Parent is not a directory",
            ));
        }
        // These name directories that exist; an entry called "." would hide
        // from every later lookup.
        if filename == "." || filename == ".." {
            return Err(vfs_error(
                FileSystemErrorKind::AlreadyExists,
                "Dot entries always exist",
            ));
        }
        if path.ends_with('/') && file_type != FileType::Directory {
            let exists = self
                .resolve_path_from_with_options(
                    &parent_entry,
                    &parent_mount,
                    &filename,
                    &PathResolutionOptions::no_follow(),
                )
                .is_ok();
            return Err(vfs_error(
                if exists {
                    FileSystemErrorKind::AlreadyExists
                } else {
                    FileSystemErrorKind::NotFound
                },
                "Only a directory can be created under a name with a trailing slash",
            ));
        }
        parent_mount.check_writable()?;
        debug_assert!(
            parent_node.filesystem().is_some(),
            "VfsManager::create_file - parent_node.filesystem() is None for path '{}'",
            parent_path
        );

        // Create file using filesystem
        let filesystem = parent_node
            .filesystem()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::NotSupported, "No filesystem reference")
            })?;
        let is_directory = file_type == FileType::Directory;
        let (new_node, _) =
            Self::create_child(&filesystem, &parent_node, &filename, file_type, mode, 0)?;

        // Create VfsEntry and add to parent cache
        let new_entry = VfsEntry::new(
            Some(Arc::downgrade(&parent_entry)),
            filename.clone(),
            new_node.clone(),
        );

        parent_entry.add_child(filename.clone(), new_entry);
        super::notify::emit(
            &parent_node,
            super::notify::Kind::Created,
            &filename,
            is_directory,
            0,
        );

        Ok(new_node)
    }

    /// Create a directory at the specified path
    ///
    /// This will create a new directory in the filesystem at the given path.
    ///
    /// # Arguments
    /// * `path` - The path where the directory should be created.
    ///
    /// # Errors
    /// Returns an error if the parent directory does not exist, the filesystem cannot be resolved,
    /// or if the directory cannot be created.
    /// Returns `Busy` if namespace mutation would block with preemption disabled.
    ///
    pub fn create_dir(&self, path: &str) -> Result<(), FileSystemError> {
        self.create_file(path, FileType::Directory)
    }

    /// Register against a resolved, readable directory while excluding
    /// namespace mutations. Views which explicitly share an inode share its
    /// notifications; unrelated filesystem identities cannot cross-deliver.
    pub fn watch_directory(
        &self,
        path: &str,
        path_options: &PathResolutionOptions,
        queue: &super::notify::ChangeQueue,
        options: super::notify::WatchOptions,
    ) -> Result<u64, FileSystemError> {
        let _namespace_guard = lock_namespace_mutations()?;
        let (entry, _) = self.resolve_path_with_options(path, path_options)?;
        let node = entry.node();
        let metadata = node.metadata()?;
        if metadata.file_type != FileType::Directory {
            return Err(vfs_error(
                FileSystemErrorKind::NotADirectory,
                "Directory watch requires a directory",
            ));
        }
        access::check(node.as_ref(), READ)?;
        if metadata.permissions.inode().is_none() && !metadata.permissions.readable() {
            return Err(vfs_error(
                FileSystemErrorKind::PermissionDenied,
                "Directory watch requires read access",
            ));
        }
        queue.watch(node, options)
    }

    /// Create a symbolic link at the specified path
    ///
    /// This will create a new symbolic link in the filesystem at the given path,
    /// pointing to the specified target path.
    ///
    /// # Arguments
    /// * `path` - The path where the symbolic link should be created.
    /// * `target_path` - The path that the symbolic link should point to.
    ///
    /// # Errors
    /// Returns an error if the parent directory does not exist, the filesystem cannot be resolved,
    /// or if the symbolic link cannot be created.
    /// Returns `Busy` if namespace mutation would block with preemption disabled.
    ///
    pub fn create_symlink(&self, path: &str, target_path: &str) -> Result<(), FileSystemError> {
        self.create_file(path, FileType::SymbolicLink(target_path.to_string()))
    }

    /// Remove a file at the specified path
    ///
    /// This will remove the file from the filesystem and update the mount tree.
    ///
    /// # Arguments
    /// * `path` - The path of the file to remove.
    ///
    /// # Errors
    /// Returns an error if the path does not exist, is not a file, or if
    /// the filesystem cannot be resolved.
    /// Returns `Busy` if namespace mutation would block with preemption disabled.
    ///
    pub fn remove(&self, path: &str) -> Result<(), FileSystemError> {
        self.remove_impl(path, None)
    }

    /// Remove a final directory entry with unlink/rmdir type checking. Both
    /// validation and mutation use the namespace guard so another namespace
    /// cannot replace the checked entry before the driver removes it.
    pub fn remove_with_kind(&self, path: &str, directory: bool) -> Result<(), FileSystemError> {
        self.remove_impl(path, Some(directory))
    }

    fn remove_impl(&self, path: &str, directory: Option<bool>) -> Result<(), FileSystemError> {
        let _namespace_guard = lock_namespace_changes()?;
        if directory.is_some() && path.is_empty() {
            return Err(vfs_error(
                FileSystemErrorKind::NotFound,
                "Empty remove pathname",
            ));
        }
        // Shared filesystem contexts can change cwd concurrently. Anchor once
        // so the target check and parent lookup use the same directory, while
        // retaining symlink/.. and trailing slash semantics for the path walker.
        let anchored_path = self.resolve_path_to_absolute(path);
        let path = anchored_path.as_str();
        // A trailing slash must never make the check refer to a symlink target
        // while the filesystem callback removes the symlink itself. Preserve
        // all intermediate components, but require an actual final directory.
        let lookup = if directory.is_some() {
            path.trim_end_matches('/')
        } else {
            path
        };
        let lookup = if lookup.is_empty() && path.starts_with('/') {
            "/"
        } else {
            lookup
        };
        // Resolve the entry to be removed - use no_follow to follow intermediate symlinks
        // but not the final component (like POSIX rm behavior)
        let options = PathResolutionOptions::no_follow();
        let (entry_to_remove, mount_point) = self.resolve_path_with_options(lookup, &options)?;
        mount_point.check_writable()?;
        if let Some(directory) = directory {
            let is_directory = entry_to_remove.node().is_directory()?;
            if (path.ends_with('/') || directory) && !is_directory {
                return Err(vfs_error(
                    FileSystemErrorKind::NotADirectory,
                    "Removal requires a directory",
                ));
            }
            if !directory && is_directory {
                return Err(vfs_error(
                    FileSystemErrorKind::IsADirectory,
                    "Cannot unlink a directory",
                ));
            }
            if Arc::ptr_eq(&entry_to_remove, &mount_point.root) {
                return Err(vfs_error(
                    FileSystemErrorKind::Busy,
                    "Cannot remove a mount root",
                ));
            }
        }
        // Check if the entry is involved in any mount, which would make it busy
        if self
            .mount_tree
            .is_entry_used_in_mount(&entry_to_remove, &mount_point)
        {
            return Err(vfs_error(
                if directory.is_some() {
                    FileSystemErrorKind::Busy
                } else {
                    FileSystemErrorKind::NotSupported
                },
                "Resource is busy",
            ));
        }

        // Split path into parent and filename
        let (parent_path, filename) = self.split_parent_child(path)?;
        if directory.is_some() && (filename == "." || filename == "..") {
            return Err(vfs_error(
                FileSystemErrorKind::InvalidPath,
                "Cannot remove dot entries",
            ));
        }

        // Resolve parent directory using MountTreeV2 (follow all symlinks for parent path)
        let parent_entry = self.resolve_path(&parent_path)?.0;
        let parent_node = parent_entry.node();

        access::check_removal(parent_node.as_ref(), entry_to_remove.node().as_ref())?;
        // Remove from filesystem
        let filesystem = parent_node
            .filesystem()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::NotSupported, "No filesystem reference")
            })?;
        if directory == Some(true)
            && filesystem
                .readdir(&entry_to_remove.node())?
                .iter()
                .any(|entry| entry.name != "." && entry.name != "..")
        {
            return Err(vfs_error(
                FileSystemErrorKind::DirectoryNotEmpty,
                "Directory not empty",
            ));
        }
        let removed_node = entry_to_remove.node();
        let is_directory = removed_node.is_directory()?;
        filesystem.remove(&parent_node, &filename)?;

        // Remove from parent cache
        let _ = parent_entry.remove_child(&filename);
        super::notify::emit(
            &parent_node,
            super::notify::Kind::Deleted,
            &filename,
            is_directory,
            0,
        );
        if is_directory {
            super::notify::emit(&removed_node, super::notify::Kind::RemovedSelf, "", true, 0);
        }

        // A bound Unix socket is identified by this inode, not its pathname.
        // Unlinking the name leaves the socket bound; new lookups fail.
        Ok(())
    }

    /// Get metadata for a file at the specified path
    ///
    /// This will resolve the path using the MountTreeV2 and return the metadata
    /// for the file represented by the resolved VfsEntry.
    ///
    /// # Arguments
    /// * `path` - The path of the file to get metadata for.
    ///
    /// # Errors
    /// Returns an error if the path does not exist, is not a file, or if
    /// the filesystem cannot be resolved.
    ///
    pub fn metadata(&self, path: &str) -> Result<FileMetadata, FileSystemError> {
        // Resolve path to VfsEntry
        let entry = self.resolve_path(path)?.0;

        // Get VfsNode and return metadata
        let node = entry.node();

        node.metadata()
    }

    /// Get metadata without following the final symbolic link.
    /// Symbolic links in parent components are still followed.
    pub fn symlink_metadata(&self, path: &str) -> Result<FileMetadata, FileSystemError> {
        let entry = self
            .resolve_path_with_options(path, &PathResolutionOptions::no_follow())?
            .0;
        entry.node().metadata()
    }

    /// Read directory entries at the specified path
    ///
    /// This will resolve the path using the MountTreeV2 and return a list of
    /// directory entries for the directory represented by the resolved VfsEntry.
    ///
    /// # Arguments
    /// * `path` - The path of the directory to read.
    ///
    /// # Errors
    /// Returns an error if the path does not exist, is not a directory, or if
    /// the filesystem cannot be resolved.
    ///
    pub fn readdir(&self, path: &str) -> Result<Vec<DirectoryEntryInternal>, FileSystemError> {
        // Resolve path to VfsEntry
        let entry = self.resolve_path(path)?.0;

        // Get VfsNode
        let node = entry.node();

        // Check if it's a directory
        if !node.is_directory()? {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Not a directory",
            ));
        }

        // Get filesystem from node
        let fs_ref = node.filesystem().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Node has no filesystem reference",
            )
        })?;

        let filesystem = fs_ref.upgrade().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Filesystem reference is dead",
            )
        })?;

        access::check(node.as_ref(), READ)?;
        // Call filesystem's readdir
        filesystem.readdir(&node)
    }

    /// Set current working directory by path
    ///
    /// This will change the current working directory to the specified path.
    ///
    /// # Arguments
    /// * `path` - The path to set as the current working directory.
    ///
    /// # Errors
    /// Returns an error if the path does not exist, is not a directory, or if
    /// the filesystem cannot be resolved.
    ///
    pub fn set_cwd_by_path(&self, path: &str) -> Result<(), FileSystemError> {
        let (entry, mount_point) = self.resolve_path(path)?;

        self.set_cwd(entry, mount_point)
    }

    /// Set current working directory
    ///
    /// This sets the current working directory to the specified VfsEntry and MountPoint.
    /// The entry must be a directory.
    ///
    /// # Arguments
    /// * `entry` - The VfsEntry representing the directory
    /// * `mount_point` - The MountPoint where the directory is mounted
    ///
    pub fn set_cwd(
        &self,
        entry: Arc<VfsEntry>,
        mount_point: Arc<MountPoint>,
    ) -> Result<(), FileSystemError> {
        // Verify it's a directory
        let node = entry.node();

        if !node.is_directory()? {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Not a directory",
            ));
        }

        access::check(node.as_ref(), EXECUTE)?;

        *self.cwd.write() = Some((entry, mount_point));
        Ok(())
    }

    /// Get current working directory
    ///
    /// This returns the current working directory as an `Arc<VfsEntry>`.
    ///
    /// If the current working directory is not set, it returns `None`.
    ///
    /// # Returns
    /// An `Option<Arc<VfsEntry>>` containing the current working directory entry,
    /// or `None` if the current working directory is not set.
    ///
    pub fn get_cwd(&self) -> Option<(Arc<VfsEntry>, Arc<MountPoint>)> {
        self.cwd.read().clone()
    }

    /// Get current working directory as path string
    ///
    /// This returns the current working directory as a path string.
    /// If the current working directory is not set, it returns "/".
    ///
    /// # Returns
    /// A `String` containing the current working directory path.
    ///
    pub fn get_cwd_path(&self) -> String {
        if let Some((entry, mount_point)) = self.get_cwd() {
            self.build_absolute_path(&entry, &mount_point)
        } else {
            "/".to_string()
        }
    }

    /// Resolve an existing path in this namespace, including symbolic links.
    /// Parent components are interpreted after following the preceding link.
    pub fn canonicalize(&self, path: &str) -> Result<String, FileSystemError> {
        let (entry, mount) = self.resolve_path(path)?;
        Ok(self.build_absolute_path(&entry, &mount))
    }

    /// Build absolute path from VfsEntry and MountPoint
    ///
    /// This safely constructs the absolute path for a given VfsEntry by using
    /// MountPoint information, avoiding potential issues with Weak references.
    ///
    /// # Arguments
    /// * `entry` - The VfsEntry to build the path for
    /// * `mount_point` - The MountPoint containing this entry
    ///
    /// # Returns
    /// A `String` containing the absolute path
    pub fn build_absolute_path(
        &self,
        entry: &Arc<VfsEntry>,
        mount_point: &Arc<MountPoint>,
    ) -> String {
        // Build relative path within the mount point
        let mut path_components = Vec::new();
        let mut current = Some(entry.clone());
        let mount_root = &mount_point.root;

        // Traverse up to the mount root
        while let Some(entry) = current {
            // Stop if we've reached the mount root
            if Arc::ptr_eq(&entry, mount_root) {
                break;
            }

            let (name, parent) = entry.location();
            path_components.push(name);
            current = parent;
        }

        // Get the mount path using MountTree's method
        let mount_path = self.mount_tree.get_mount_absolute_path(mount_point);

        if path_components.is_empty() {
            // This is the mount root itself
            mount_path
        } else {
            path_components.reverse();
            let relative_path = path_components.join("/");

            if mount_path == "/" {
                alloc::format!("/{}", relative_path)
            } else {
                alloc::format!("{}/{}", mount_path, relative_path)
            }
        }
    }

    /// Create a device file
    ///
    /// This will create a new device file in the filesystem at the given path.
    ///
    /// # Arguments
    /// * `path` - The path where the device file should be created.
    /// * `device_info` - Information about the device file to create (e.g.,
    /// device type, major/minor numbers, etc.).
    ///
    /// # Errors
    /// Returns an error if the parent directory does not exist, the filesystem cannot be resolved,
    /// or if the device file cannot be created.
    /// Returns `Busy` if namespace mutation would block with preemption disabled.
    ///
    pub fn create_device_file(
        &self,
        path: &str,
        device_info: DeviceFileInfo,
    ) -> Result<(), FileSystemError> {
        let file_type = match device_info.device_type {
            crate::device::DeviceType::Char => FileType::CharDevice(device_info),
            crate::device::DeviceType::Block => FileType::BlockDevice(device_info),
            _ => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Unsupported device type",
                ));
            }
        };

        self.create_file(path, file_type)
    }

    /// Resolve a path to both VfsEntry and MountPoint
    ///
    /// Automatically handles both absolute paths (starting with '/') and relative paths
    /// (resolved from current working directory). This is the main path resolution API.
    ///
    /// Returns both VfsEntry and MountPoint for consistency with other resolution APIs.
    pub fn resolve_path(
        &self,
        path: &str,
    ) -> Result<(Arc<VfsEntry>, Arc<MountPoint>), FileSystemError> {
        self.resolve_path_with_options(path, &PathResolutionOptions::default())
    }

    /// Resolve a path with specified options
    pub fn resolve_path_with_options(
        &self,
        path: &str,
        options: &PathResolutionOptions,
    ) -> Result<(Arc<VfsEntry>, Arc<MountPoint>), FileSystemError> {
        // Check if the path is absolute
        if path.starts_with('/') {
            // Absolute path - resolve from root
            self.mount_tree.resolve_path_with_options(path, options)
        } else {
            // Relative path - resolve from current working directory
            let cwd = self.get_cwd();
            if let Some((base_entry, base_mount)) = cwd {
                // Resolve relative to current working directory
                self.resolve_path_from_with_options(&base_entry, &base_mount, path, options)
            } else {
                Err(FileSystemError::new(
                    FileSystemErrorKind::InvalidPath,
                    "Relative path resolution requires a current working directory",
                ))
            }
        }
    }

    /// Resolve a path from a specific base directory (for *at system calls)
    ///
    /// This method resolves a path starting from the specified base directory.
    /// It's specifically designed for *at system calls (openat, fstatat, etc.).
    ///
    /// Returns both VfsEntry and MountPoint for efficient use.
    pub fn resolve_path_from(
        &self,
        base_entry: &Arc<VfsEntry>,
        base_mount: &Arc<MountPoint>,
        path: &str,
    ) -> Result<(Arc<VfsEntry>, Arc<MountPoint>), FileSystemError> {
        self.resolve_path_from_with_options(
            base_entry,
            base_mount,
            path,
            &PathResolutionOptions::default(),
        )
    }

    /// Resolve a path from an optional base directory with options
    pub fn resolve_path_from_with_options(
        &self,
        base_entry: &Arc<VfsEntry>,
        base_mount: &Arc<MountPoint>,
        path: &str,
        options: &PathResolutionOptions,
    ) -> Result<(Arc<VfsEntry>, Arc<MountPoint>), FileSystemError> {
        if path.starts_with('/') {
            // Absolute path - ignore base and resolve from root
            self.mount_tree.resolve_path_with_options(path, options)
        } else {
            // Relative path with explicit base (for *at syscalls)
            self.mount_tree.resolve_path_from_with_options(
                Some(base_entry),
                Some(base_mount),
                path,
                options,
            )
        }
    }

    /// Resolve a path to mount point (returns `VfsEntryRef` instead of `Arc<VfsEntry>`)
    ///
    /// This is useful for operations that need to work with mount point information
    /// but don't necessarily need strong references to entries.
    ///
    /// # Arguments
    /// * `path` - The path to resolve
    ///
    /// # Returns
    /// Returns a tuple of `(VfsEntryRef, Arc<MountPoint>)` on success
    pub fn resolve_mount_point(&self, path: &str) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        self.resolve_mount_point_with_options(path, &PathResolutionOptions::default())
    }

    /// Resolve a path to mount point with specified options
    pub fn resolve_mount_point_with_options(
        &self,
        path: &str,
        options: &PathResolutionOptions,
    ) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        // Check if the path is absolute
        if path.starts_with('/') {
            // Absolute path - resolve from root
            self.mount_tree
                .resolve_mount_point_with_options(path, options)
        } else {
            // Relative path - resolve from current working directory
            let cwd = self.get_cwd();
            if let Some((base_entry, base_mount)) = cwd {
                // Resolve relative to current working directory
                self.resolve_mount_point_from_with_options(&base_entry, &base_mount, path, options)
            } else {
                Err(vfs_error(
                    FileSystemErrorKind::InvalidPath,
                    "Relative path resolution requires a current working directory",
                ))
            }
        }
    }

    pub fn resolve_mount_point_from(
        &self,
        base_entry: &Arc<VfsEntry>,
        base_mount: &Arc<MountPoint>,
        path: &str,
        options: &PathResolutionOptions,
    ) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        self.resolve_mount_point_from_with_options(base_entry, base_mount, path, options)
    }

    pub fn resolve_mount_point_from_with_options(
        &self,
        base_entry: &Arc<VfsEntry>,
        base_mount: &Arc<MountPoint>,
        path: &str,
        options: &PathResolutionOptions,
    ) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        if path.starts_with('/') {
            // Absolute path - resolve from root
            self.mount_tree
                .resolve_mount_point_with_options(path, options)
        } else {
            // Relative path with explicit base (for *at syscalls)
            self.mount_tree.resolve_mount_point_from_with_options(
                Some(base_entry),
                Some(base_mount),
                path,
                options,
            )
        }
    }

    /// Create a hard link
    ///
    /// This will create a hard link where the source file is linked to the target path.
    /// Both paths will refer to the same underlying file data.
    ///
    /// # Arguments
    /// * `source_path` - Path of the existing file to link to
    /// * `target_path` - Path where the hard link should be created
    ///
    /// # Errors
    /// Returns an error if the source doesn't exist, target already exists,
    /// filesystems don't match, or hard links aren't supported.
    /// Returns `Busy` if namespace mutation would block with preemption disabled.
    ///
    pub fn create_hardlink(
        &self,
        source_path: &str,
        target_path: &str,
    ) -> Result<(), FileSystemError> {
        self.create_hardlink_with_options(
            source_path,
            target_path,
            &PathResolutionOptions::default(),
        )
    }

    /// Create a hard link with explicit final-source symlink handling.
    /// Linux linkat does not follow the final symlink unless requested.
    pub fn create_hardlink_with_options(
        &self,
        source_path: &str,
        target_path: &str,
        source_options: &PathResolutionOptions,
    ) -> Result<(), FileSystemError> {
        let _namespace_guard = lock_namespace_changes()?;
        // Resolve source file
        let (source_entry, _source_mount) =
            self.resolve_path_with_options(source_path, source_options)?;

        let source_node = source_entry.node();

        // Check that source is a regular file (most filesystems don't support directory hard links)
        if source_node.is_directory()? {
            return Err(vfs_error(
                FileSystemErrorKind::InvalidOperation,
                "Cannot create hard link to directory",
            ));
        }

        // Split target path into parent and filename
        let (target_parent_path, target_filename) = self.split_parent_child(target_path)?;

        // Resolve target parent directory
        let (target_parent_entry, target_mount) = self.resolve_path(&target_parent_path)?;
        target_mount.check_writable()?;
        let target_parent_node = target_parent_entry.node();

        access::check(target_parent_node.as_ref(), WRITE | EXECUTE)?;
        // Check that target parent is a directory
        if !target_parent_node.is_directory()? {
            return Err(vfs_error(
                FileSystemErrorKind::NotADirectory,
                "Target parent is not a directory",
            ));
        }

        // Get filesystems for both source and target
        let source_fs = source_node
            .filesystem()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "No filesystem reference for source",
                )
            })?;

        let target_fs = target_parent_node
            .filesystem()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "No filesystem reference for target",
                )
            })?;

        // Check that both files are on the same filesystem (hard links can't cross filesystem boundaries)
        if !Arc::ptr_eq(&source_fs, &target_fs) {
            return Err(vfs_error(
                FileSystemErrorKind::CrossDevice,
                "Hard links cannot cross filesystem boundaries",
            ));
        }

        // Check if target already exists
        if target_parent_entry.get_child(&target_filename).is_some() {
            return Err(vfs_error(
                FileSystemErrorKind::FileExists,
                "Target file already exists",
            ));
        }

        // Create the hard link
        let is_directory = source_node.is_directory()?;
        let link_node =
            source_fs.create_hardlink(&target_parent_node, &target_filename, &source_node)?;

        // Create VfsEntry and add to parent cache
        let link_entry = VfsEntry::new(
            Some(Arc::downgrade(&target_parent_entry)),
            target_filename.clone(),
            link_node,
        );
        target_parent_entry.add_child(target_filename.clone(), link_entry);
        super::notify::emit(
            &target_parent_node,
            super::notify::Kind::Created,
            &target_filename,
            is_directory,
            0,
        );

        Ok(())
    }

    /// Rename or move a file or directory
    ///
    /// Moves the entry at `old_path` to `new_path`.  If an entry already exists at
    /// `new_path` it is atomically replaced according to POSIX rename(2) semantics:
    /// - A file may replace another file.
    /// - A directory may replace another **empty** directory.
    /// - A file may not replace a directory (and vice-versa).
    ///
    /// Both paths must reside on the same mounted filesystem; cross-device renames are
    /// not supported and will return a `CrossDevice` error.
    ///
    /// # Arguments
    /// * `old_path` - Path of the existing entry to rename/move
    /// * `new_path` - Destination path
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * `CrossDevice`      - Source and destination are on different filesystems
    /// * `NotFound`         - `old_path` does not exist
    /// * `IsADirectory`     - Source is a non-directory but destination is a directory
    /// * `NotADirectory`    - Source is a directory but destination is a non-directory
    /// * `DirectoryNotEmpty`- Destination is a non-empty directory
    /// * `NotSupported`     - Underlying filesystem does not support rename
    /// * `Busy`             - Namespace mutation would block with preemption disabled
    pub fn rename(&self, old_path: &str, new_path: &str) -> Result<(), FileSystemError> {
        self.rename_with_no_replace(old_path, new_path, false)
    }

    /// Optionally reject an existing destination under the same namespace lock
    /// that protects the rename itself, including dangling destination symlinks.
    pub(crate) fn rename_with_no_replace(
        &self,
        old_path: &str,
        new_path: &str,
        no_replace: bool,
    ) -> Result<(), FileSystemError> {
        let _namespace_guard = lock_namespace_changes()?;
        // Resolve old path (do not follow the final symlink, like POSIX rename)
        let options = PathResolutionOptions::no_follow();
        if old_path.is_empty() || new_path.is_empty() {
            return Err(vfs_error(
                FileSystemErrorKind::NotFound,
                "Empty rename pathname",
            ));
        }
        for path in [old_path, new_path] {
            let name = path.trim_end_matches('/').rsplit('/').next();
            if matches!(name, Some("" | "." | "..")) {
                // Report a missing parent first.
                let parent = path.trim_end_matches('/');
                let parent = &parent[..parent.rfind('/').map_or(0, |slash| slash + 1)];
                if !parent.is_empty() {
                    self.resolve_path(parent)?;
                }
                return Err(vfs_error(
                    FileSystemErrorKind::Busy,
                    "Cannot rename the root or dot entries",
                ));
            }
        }
        // The driver mutates the final directory entry itself. A trailing slash
        // must not make the retained VfsEntry refer to a symlink's target while
        // the driver renames the link. Require a real directory in this case.
        let old_lookup = old_path.trim_end_matches('/');
        let old_lookup = if old_lookup.is_empty() {
            "/"
        } else {
            old_lookup
        };
        let new_lookup = new_path.trim_end_matches('/');
        let new_lookup = if new_lookup.is_empty() {
            "/"
        } else {
            new_lookup
        };
        let (old_entry, old_mount) = self.resolve_path_with_options(old_lookup, &options)?;
        if old_path.ends_with('/') && !old_entry.node().is_directory()? {
            return Err(vfs_error(
                FileSystemErrorKind::NotADirectory,
                "Trailing slash on rename source",
            ));
        }

        // Split both paths into (parent, name)
        let (old_parent_path, old_name) = self.split_parent_child(old_path)?;
        let (new_parent_path, new_name) = self.split_parent_child(new_path)?;

        // Resolve parent directories (follow symlinks in intermediate components)
        let (old_parent_entry, old_parent_mount) = self.resolve_path(&old_parent_path)?;
        let (new_parent_entry, new_parent_mount) = self.resolve_path(&new_parent_path)?;
        old_parent_mount.check_writable()?;
        new_parent_mount.check_writable()?;

        if Arc::ptr_eq(&old_entry, &old_mount.root) {
            return Err(vfs_error(
                FileSystemErrorKind::Busy,
                "Cannot rename a mount root",
            ));
        }
        if !Arc::ptr_eq(&old_parent_mount, &new_parent_mount) {
            return Err(vfs_error(
                FileSystemErrorKind::CrossDevice,
                "Rename crosses mounts",
            ));
        }
        // Reject cycles before the driver mutates anything. Retained entry
        // parents are strong references, so moving a directory inside itself
        // would otherwise create a cycle and make getcwd loop indefinitely.
        if old_entry.node().is_directory()? {
            let mut ancestor = Some(new_parent_entry.clone());
            while let Some(entry) = ancestor {
                if entry.node().id() == old_entry.node().id() {
                    return Err(vfs_error(
                        FileSystemErrorKind::InvalidPath,
                        "Directory moved into itself",
                    ));
                }
                if Arc::ptr_eq(&entry, &new_parent_mount.root) {
                    break;
                }
                ancestor = entry.parent();
            }
        }

        let replaced_node = match self.resolve_path_with_options(new_lookup, &options) {
            Ok((entry, _)) if new_path.ends_with('/') && !entry.node().is_directory()? => {
                return Err(vfs_error(
                    FileSystemErrorKind::NotADirectory,
                    "Trailing slash on rename destination",
                ));
            }
            Ok((entry, mount)) if Arc::ptr_eq(&entry, &mount.root) => {
                return Err(vfs_error(
                    FileSystemErrorKind::Busy,
                    "Cannot replace a mount root",
                ));
            }
            Ok((entry, _)) if !no_replace && entry.node().id() == old_entry.node().id() => {
                // POSIX rename of the same file (including hard links) is a no-op.
                return Ok(());
            }
            Ok((entry, _)) => Some(entry.node()),
            Err(error)
                if error.kind == FileSystemErrorKind::NotFound
                    && (!new_path.ends_with('/') || old_entry.node().is_directory()?) =>
            {
                None
            }
            Err(error) => return Err(error),
        };

        let old_parent_node = old_parent_entry.node();
        let new_parent_node = new_parent_entry.node();

        access::check_removal(old_parent_node.as_ref(), old_entry.node().as_ref())?;
        if let Some(target) = &replaced_node {
            access::check_removal(new_parent_node.as_ref(), target.as_ref())?;
        } else {
            access::check(new_parent_node.as_ref(), WRITE | EXECUTE)?;
        }
        // Both parents must be on the same filesystem
        let old_fs = old_parent_node
            .filesystem()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "No filesystem reference for source parent",
                )
            })?;

        let new_fs = new_parent_node
            .filesystem()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "No filesystem reference for destination parent",
                )
            })?;

        if !Arc::ptr_eq(&old_fs, &new_fs) {
            return Err(vfs_error(
                FileSystemErrorKind::CrossDevice,
                "Rename cannot cross filesystem boundaries",
            ));
        }

        // A file and a directory never replace each other. Drivers assume
        // this has been checked; without it a directory swallowed a file.
        if let Some(target) = replaced_node.as_ref().filter(|_| !no_replace) {
            match (old_entry.node().is_directory()?, target.is_directory()?) {
                (true, false) => {
                    return Err(vfs_error(
                        FileSystemErrorKind::NotADirectory,
                        "Cannot replace a file with a directory",
                    ));
                }
                (false, true) => {
                    return Err(vfs_error(
                        FileSystemErrorKind::IsADirectory,
                        "Cannot replace a directory with a file",
                    ));
                }
                _ => {}
            }
        }

        if no_replace {
            match new_fs.lookup(&new_parent_node, &new_name) {
                Ok(_) => {
                    return Err(vfs_error(
                        FileSystemErrorKind::AlreadyExists,
                        "Rename destination already exists",
                    ));
                }
                Err(error) if error.kind == FileSystemErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }

        // Delegate to the filesystem driver
        let is_directory = old_entry.node().is_directory()?;
        let replaced_directory = replaced_node
            .as_ref()
            .map(|node| node.is_directory())
            .transpose()?
            .unwrap_or(false);
        old_fs.rename(&old_parent_node, &old_name, &new_parent_node, &new_name)?;

        // Update VfsEntry caches:
        // 1. Remove the old entry from its parent cache
        old_parent_entry.remove_child(&old_name);

        // 2. If a destination entry existed in the cache, evict it
        new_parent_entry.remove_child(&new_name);

        // 3. Move the original entry so cwd, children, open directory handles
        // and descendant mountpoints observe its new location too.
        old_entry.relocate(new_name.clone(), new_parent_entry.clone());
        new_parent_entry.add_child(new_name.clone(), old_entry.clone());
        let cookie = super::notify::move_cookie();
        super::notify::emit(
            &old_parent_node,
            super::notify::Kind::MovedFrom,
            &old_name,
            is_directory,
            cookie,
        );
        super::notify::emit(
            &new_parent_node,
            super::notify::Kind::MovedTo,
            &new_name,
            is_directory,
            cookie,
        );
        if is_directory {
            super::notify::emit(
                &old_entry.node(),
                super::notify::Kind::MovedSelf,
                "",
                true,
                0,
            );
        }
        if replaced_directory {
            super::notify::emit(
                replaced_node.as_ref().unwrap(),
                super::notify::Kind::RemovedSelf,
                "",
                true,
                0,
            );
        }

        Ok(())
    }

    // Helper methods

    /// Split a path into parent directory and filename
    fn split_parent_child(&self, path: &str) -> Result<(String, String), FileSystemError> {
        // Simple path normalization: remove trailing slash except for root
        let normalized = if path != "/" && path.ends_with('/') {
            path.trim_end_matches('/').to_string()
        } else {
            path.to_string()
        };

        if normalized == "/" {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidPath,
                "Cannot split root path",
            ));
        }

        if let Some(last_slash) = normalized.rfind('/') {
            let parent = if last_slash == 0 {
                "/".to_string()
            } else {
                normalized[..last_slash].to_string()
            };
            let filename = normalized[last_slash + 1..].to_string();
            Ok((parent, filename))
        } else {
            // No slash found — treat as a bare filename relative to current directory
            Ok((".".to_string(), normalized))
        }
    }

    /// Open a file relative to a given base entry and mount (for *at syscalls)
    ///
    /// # Arguments
    /// * `base_entry` - Base VfsEntry to resolve relative path from
    /// * `base_mount` - Base MountPoint for the base entry
    /// * `path` - Relative or absolute path
    /// * `flags` - Open flags
    ///
    /// # Returns
    /// `KernelObject::File(VfsFileObject)`, retaining the resolved entry and mount.
    ///
    /// Relative paths are resolved from the supplied base; absolute paths ignore
    /// the base and start at the namespace root. This is an open-only helper for
    /// *at syscall callers: unlike [`Self::open`], it does not perform exclusive
    /// creation when `O_CREAT | O_EXCL` is supplied. Creation remains the caller's
    /// responsibility in this path.
    ///
    /// # Errors
    /// Returns path resolution or filesystem open errors. All opens also
    /// return `Busy` if namespace mutation would block with preemption disabled;
    /// lookup and driver open must be serialized with unlink/inode reuse.
    pub fn open_from(
        &self,
        base_entry: &Arc<VfsEntry>,
        base_mount: &Arc<MountPoint>,
        path: &str,
        flags: u32,
    ) -> Result<KernelObject, FileSystemError> {
        let mut namespace_guard = Some(lock_namespace_mutations()?);
        let (entry, mount_point) = self.resolve_path_from(base_entry, base_mount, path)?;
        let node = entry.node();
        let grant = access::FileGrant::acquire(node.as_ref(), access::open_access(flags)?)?;
        let file_type = node.file_type()?;
        Self::check_device_open(&mount_point, &file_type)?;
        Self::check_write_open(&mount_point, &file_type, flags)?;
        let filesystem = node.filesystem().and_then(|w| w.upgrade()).ok_or_else(|| {
            FileSystemError::new(FileSystemErrorKind::NotSupported, "No filesystem reference")
        })?;
        if !filesystem.open_requires_namespace_lock() {
            drop(namespace_guard.take());
        }
        let inner_file_obj = filesystem.open(&node, flags)?;
        let vfs_file_obj = super::core::VfsFileObject::new(
            inner_file_obj,
            entry,
            mount_point,
            path.to_string(),
            flags,
            grant,
        );
        Ok(KernelObject::File(Arc::new(vfs_file_obj)))
    }

    /// Resolve a relative path to an absolute path using the current working directory
    ///
    /// If the path is already absolute, returns it as-is.
    /// If the path is relative, combines it with the current working directory.
    ///
    /// # Arguments
    /// * `path` - The path to resolve (relative or absolute)
    ///
    /// # Returns
    /// An absolute path string
    pub fn resolve_path_to_absolute(&self, path: &str) -> String {
        // This only anchors a relative path. Resolving `..` lexically changes
        // symlink/../file and loses errors such as regular-file/.. or file/.
        // Keep every component and trailing slash for the VFS path walker.
        if path.starts_with('/') || path.is_empty() {
            path.to_string()
        } else {
            self.get_cwd_path() + "/" + path
        }
    }
}

/// Initialize the global VFS manager (Arc) so it can be retrieved later
pub fn init_global_vfs_manager() -> Arc<VfsManager> {
    GLOBAL_VFS_MANAGER
        .call_once(|| Arc::new(VfsManager::new()))
        .clone()
}

/// Retrieve the global VFS manager (Arc)
pub fn get_global_vfs_manager() -> Arc<VfsManager> {
    GLOBAL_VFS_MANAGER
        .get()
        .expect("global VFS manager not initialized")
        .clone()
}

/// Retrieve the global VFS manager safely (returns None if not initialized)
pub fn get_global_vfs_manager_safe() -> Option<Arc<VfsManager>> {
    GLOBAL_VFS_MANAGER.get().map(|mgr| mgr.clone())
}

#[cfg(test)]
mod exclusive_create_tests {
    use super::{O_CREAT, O_EXCL, VfsManager, lock_namespace_mutations};
    use crate::fs::{FileSystemErrorKind, FileType, SeekFrom};
    use alloc::sync::Arc;

    const CREATE_NEW: u32 = 0x2 | O_CREAT | O_EXCL;

    fn assert_open_error(vfs: &VfsManager, path: &str, flags: u32, kind: FileSystemErrorKind) {
        match vfs.open(path, flags) {
            Err(error) => assert_eq!(error.kind, kind, "{path}"),
            Ok(_) => panic!("unexpectedly opened {path}"),
        }
    }

    #[test_case]
    fn exclusive_create_opens_new_read_write_file() {
        let vfs = VfsManager::new();
        let handle = vfs.open("/new", CREATE_NEW).unwrap();
        let file = handle.as_file().unwrap();
        assert_eq!(file.write(b"new contents").unwrap(), 12);
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut bytes = [0; 12];
        assert_eq!(file.read(&mut bytes).unwrap(), bytes.len());
        assert_eq!(&bytes, b"new contents");
    }

    #[test_case]
    fn exclusive_create_rejects_existing_entries_without_truncating() {
        let vfs = VfsManager::new();
        let handle = vfs.open("/existing", CREATE_NEW).unwrap();
        let file = handle.as_file().unwrap();
        file.write(b"keep").unwrap();
        vfs.create_dir("/dir").unwrap();
        vfs.create_symlink("/dangling", "/absent").unwrap();
        vfs.create_symlink("/link", "/existing").unwrap();

        for path in ["/existing", "/dir", "/dangling", "/link"] {
            assert_open_error(
                &vfs,
                path,
                CREATE_NEW | 0x200,
                FileSystemErrorKind::AlreadyExists,
            );
        }
        assert!(vfs.resolve_path("/absent").is_err());
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut bytes = [0; 4];
        assert_eq!(file.read(&mut bytes).unwrap(), bytes.len());
        assert_eq!(&bytes, b"keep");
    }

    #[test_case]
    fn exclusive_create_rejects_invalid_paths() {
        let vfs = VfsManager::new();
        for path in ["", "/", "/new/"] {
            assert_open_error(&vfs, path, CREATE_NEW, FileSystemErrorKind::InvalidPath);
        }
        for path in [".", "..", "/.", "/.."] {
            assert_open_error(&vfs, path, CREATE_NEW, FileSystemErrorKind::AlreadyExists);
        }
        assert_open_error(
            &vfs,
            "/absent/new",
            CREATE_NEW,
            FileSystemErrorKind::NotFound,
        );
        assert!(vfs.resolve_path("/new").is_err());
    }

    #[test_case]
    fn exclusive_create_resolves_parent_symlinks_and_cwd() {
        let vfs = VfsManager::new();
        vfs.create_dir("/dir").unwrap();
        vfs.create_symlink("/alias", "/dir").unwrap();
        vfs.open("/alias/first", CREATE_NEW).unwrap();
        assert!(vfs.resolve_path("/dir/first").is_ok());
        vfs.set_cwd_by_path("/dir").unwrap();
        vfs.open("second", CREATE_NEW).unwrap();
        assert!(vfs.resolve_path("/dir/second").is_ok());
        assert_open_error(&vfs, "third/", CREATE_NEW, FileSystemErrorKind::InvalidPath);
        assert!(vfs.resolve_path("/dir/third").is_err());
        vfs.create_dir("/dir/child").unwrap();
        vfs.create_symlink("/nested", "/dir/child").unwrap();
        vfs.open("../nested/../third", CREATE_NEW).unwrap();
        assert!(vfs.resolve_path("/dir/third").is_ok());
        assert!(vfs.resolve_path("/third").is_err());
    }

    #[test_case]
    fn exclusive_create_handle_retains_created_file_after_path_replacement() {
        let vfs = VfsManager::new();
        let original = vfs.open("/file", CREATE_NEW).unwrap();
        original.as_file().unwrap().write(b"original").unwrap();
        vfs.rename("/file", "/renamed").unwrap();
        let replacement = vfs.open("/file", CREATE_NEW).unwrap();
        replacement.as_file().unwrap().write(b"replaced").unwrap();

        let file = original.as_file().unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut bytes = [0; 8];
        assert_eq!(file.read(&mut bytes).unwrap(), bytes.len());
        assert_eq!(&bytes, b"original");
    }

    #[test_case]
    fn namespace_mutations_exclude_other_managers_without_blocking_in_atomic_context() {
        let filesystem = super::super::drivers::tmpfs::TmpFS::new(0);
        let original = Arc::new(VfsManager::new_with_root(filesystem.clone()));
        original
            .create_file("/existing", FileType::RegularFile)
            .unwrap();
        let shared = VfsManager::clone_with_shared_mount_namespace(&original);
        let independent = Arc::new(VfsManager::new_with_root(filesystem));
        let (base, mount) = original.resolve_path("/").unwrap();

        {
            let _namespace_guard = lock_namespace_mutations().unwrap();
            let _preempt_guard = crate::sync::PreemptGuard::new();
            assert!(!crate::sync::preemptible());
            for vfs in [&shared, &independent] {
                assert_open_error(vfs, "/new", CREATE_NEW, FileSystemErrorKind::Busy);
                assert_eq!(
                    vfs.create_file("/ordinary", FileType::RegularFile)
                        .unwrap_err()
                        .kind,
                    FileSystemErrorKind::Busy,
                );
                assert_eq!(
                    vfs.remove("/existing").unwrap_err().kind,
                    FileSystemErrorKind::Busy
                );
                assert_eq!(
                    vfs.rename("/existing", "/moved").unwrap_err().kind,
                    FileSystemErrorKind::Busy
                );
                assert_eq!(
                    vfs.rename_with_no_replace("/existing", "/moved", true)
                        .unwrap_err()
                        .kind,
                    FileSystemErrorKind::Busy
                );
                assert_eq!(
                    vfs.create_hardlink("/existing", "/linked")
                        .unwrap_err()
                        .kind,
                    FileSystemErrorKind::Busy
                );
                // Read-only opens also pin the inode before unlink can reuse
                // it, so they cannot race namespace mutation in atomic context.
                assert_open_error(vfs, "/existing", 0x2, FileSystemErrorKind::Busy);
                assert_open_error(vfs, "/existing", 0, FileSystemErrorKind::Busy);
            }
            assert!(matches!(
                shared.open_from(&base, &mount, "existing", 0x2),
                Err(error) if error.kind == FileSystemErrorKind::Busy
            ));
        }

        assert!(original.resolve_path("/existing").is_ok());
        for path in ["/new", "/ordinary", "/moved", "/linked"] {
            assert!(original.resolve_path(path).is_err());
        }
        original.open("/new", CREATE_NEW).unwrap();
    }
}

#[cfg(test)]
mod device_open_reentry_tests {
    use super::*;
    use crate::device::{Device, DeviceType, manager::DeviceManager};
    use crate::object::capability::{ControlOps, MemoryMappingInfo, MemoryMappingOps, Selectable};
    use alloc::sync::Weak;
    use core::any::Any;
    use core::sync::atomic::{AtomicUsize, Ordering};

    struct FirmwareDevice {
        vfs: Weak<VfsManager>,
        opens: AtomicUsize,
    }

    impl Device for FirmwareDevice {
        fn open(self: Arc<Self>) -> Result<Arc<dyn Device>, &'static str> {
            // Fail promptly on the regression instead of wedging the test runner.
            let guard = NAMESPACE_MUTATIONS
                .try_lock()
                .ok_or("device open retained the namespace lock")?;
            drop(guard);
            let vfs = self.vfs.upgrade().ok_or("missing test VFS")?;
            let firmware = vfs
                .open("/firmware", 0)
                .map_err(|_| "firmware open failed")?;
            let mut bytes = [0; 4];
            firmware.as_file().unwrap().read(&mut bytes).unwrap();
            assert_eq!(&bytes, b"test");
            self.opens.fetch_add(1, Ordering::Relaxed);
            Ok(self)
        }
        fn device_type(&self) -> DeviceType {
            DeviceType::Char
        }
        fn name(&self) -> &'static str {
            "firmware-test"
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }
    impl ControlOps for FirmwareDevice {
        fn control(&self, _: u32, _: usize) -> Result<i32, &'static str> {
            Err("unsupported")
        }
    }
    impl MemoryMappingOps for FirmwareDevice {
        fn get_mapping_info(&self, _: usize, _: usize) -> Result<MemoryMappingInfo, &'static str> {
            Err("unsupported")
        }
        fn on_mapped(&self, _: usize, _: u64, _: usize, _: usize) {}
        fn on_unmapped(&self, _: usize, _: usize) {}
        fn supports_mmap(&self) -> bool {
            false
        }
    }
    impl Selectable for FirmwareDevice {
        fn wait_until_ready(
            &self,
            _: crate::object::capability::selectable::ReadyInterest,
            _: &mut crate::arch::Trapframe,
            _: Option<u64>,
            _: u64,
        ) -> crate::object::capability::selectable::SelectWaitOutcome {
            crate::object::capability::selectable::SelectWaitOutcome::Ready
        }
    }

    #[test_case]
    fn devfs_open_can_load_firmware_through_each_vfs_open_entrypoint() {
        let manager = DeviceManager::new_for_test();
        let vfs = Arc::new(VfsManager::new());
        let device = Arc::new(FirmwareDevice {
            vfs: Arc::downgrade(&vfs),
            opens: AtomicUsize::new(0),
        });
        manager.register_device_with_name("firmware-test".to_string(), device.clone());
        vfs.open("/firmware", 0x2 | O_CREAT | O_EXCL)
            .unwrap()
            .as_file()
            .unwrap()
            .write(b"test")
            .unwrap();
        vfs.create_dir("/dev").unwrap();
        vfs.mount(
            super::super::drivers::devfs::DevFS::new_with_device_manager(&manager),
            "/dev",
            0,
        )
        .unwrap();
        vfs.create_symlink("/decoder", "/dev/firmware-test")
            .unwrap();
        let (base, mount) = vfs.resolve_path("/dev").unwrap();
        drop(vfs.open("/dev/firmware-test", 0x2).unwrap());
        drop(vfs.open("/decoder", 0).unwrap());
        drop(vfs.open_at(None, "/dev/firmware-test", 0x2, 0).unwrap());
        drop(
            vfs.open_at(Some((&base, &mount)), "firmware-test", 0, 0)
                .unwrap(),
        );
        drop(vfs.open_from(&base, &mount, "firmware-test", 0x2).unwrap());
        assert_eq!(device.opens.load(Ordering::Relaxed), 5);
    }
}
