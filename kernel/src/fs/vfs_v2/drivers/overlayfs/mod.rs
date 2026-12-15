//! OverlayFS v2 - Overlay filesystem implementation for VFS v2
//!
//! This module provides a union/overlay view of multiple filesystems, allowing
//! files and directories from multiple source filesystems to appear as a single
//! unified filesystem hierarchy.
//!
//! ## Features
//!
//! - **Multi-layer support**: Combines an optional upper layer (read-write) with
//!   multiple lower layers (read-only) in priority order
//! - **Copy-up semantics**: Modifications to lower layer files are copied to the
//!   upper layer before modification
//! - **Whiteout support**: A whiteout `.wh.<name>` in any layer hides `<name>`
//!   in the layers below it, and a directory holding `.wh..wh..opq` does not
//!   merge with the layers below, so unpacked OCI image layers stack as they
//!   are
//! - **Mount point aware**: Handles crossing mount boundaries correctly when
//!   resolving paths across layers
//!
//! ## Usage
//!
//! ```rust,no_run
//! // Create overlay with upper and lower layers
//! let overlay = OverlayFS::new(
//!     Some((upper_mount, upper_entry)),  // Upper layer for writes
//!     vec![(lower_mount, lower_entry)],  // Lower layers (read-only)
//!     "my_overlay".to_string()
//! )?;
//! ```
//!
//! ## Cross-VFS Support
//!
//! - **Cross-VFS overlays supported**: Upper and lower layers can come from
//!   different VFS managers, enabling flexible overlay configurations
//! - **Seamless integration**: Mount points from different VFS managers are
//!   unified transparently through the overlay interface
//!
//! ## Limitations
//!
//! - Upper layer is required for write operations
//! - Whiteouts and opaque markers are files named `.wh.*`; such names cannot
//!   be created through the overlay and are never visible in it
//! - Rename supports adjacent, single-link, pure-upper regular files on TmpFS.
//!   Lower-backed sources, whiteouts, directory moves and backing mounts are
//!   rejected; replacing a lower regular destination does not require copy-up.

use crate::shield::access::InodeAccess;

use crate::sync::{IrqRwSpinLock, Mutex, MutexGuard};
use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::{
    collections::{BTreeMap, BTreeSet},
    format,
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::any::Any;

use crate::driver_initcall;
use crate::fs::vfs_v2::core::{
    DirectoryEntryInternal, FileSystemId, FileSystemOperations, VfsEntry, VfsNode,
};
use crate::fs::vfs_v2::mount_tree::MountPoint;
use crate::fs::{
    FileMetadata, FileObject, FileSystemDriver, FileSystemError, FileSystemErrorKind, FileType,
    SeekFrom, VfsManager, get_fs_driver_manager,
};
use crate::object::capability::{ControlOps, MemoryMappingOps, StreamError, StreamOps};
use crate::vm::vmem::MemoryArea;

/// OverlayFS implementation for VFS v2
///
/// This filesystem provides a unified view of multiple underlying filesystems
/// by layering them on top of each other. Files and directories from all layers
/// are merged, with the upper layer taking precedence for writes and the lower
/// layers providing fallback content.
///
/// ## Layer Resolution
///
/// When resolving files or directories:
/// 1. Check upper layer first (if present), then lower layers in priority order
/// 2. A whiteout, an opaque directory or a non-directory in one layer ends the
///    search below it
/// 3. Return first match found; a directory merges every layer down to there
///
/// ## Write Operations
///
/// All write operations are performed on the upper layer. If a file exists
/// only in lower layers, it is first copied to the upper layer (copy-up)
/// before modification.
#[derive(Clone)]
pub struct OverlayFS {
    /// Unique filesystem identifier
    fs_id: FileSystemId,
    /// Upper layer for write operations (may be None for read-only overlay)
    upper: Option<(Arc<MountPoint>, Arc<VfsEntry>)>,
    /// Lower layers (in priority order, highest priority first)
    lower_layers: Vec<(Arc<MountPoint>, Arc<VfsEntry>)>,
    /// Filesystem name
    name: String,
    /// Root node (composite of all layers)
    root_node: Arc<OverlayNode>,
    /// Overlay inode identities are independent of backing filesystems and
    /// remain stable when a lower path is copied to the upper layer.
    inode_ids: Arc<IrqRwSpinLock<OverlayInodeIds>>,
    /// Serialize backing namespace publication with overlay identity readers.
    /// VFS's global NAMESPACE_MUTATIONS lock separately excludes mutations via
    /// other aliases of the backing layers throughout the driver operation.
    /// This must be sleepable: lower-layer lookup can perform I/O.
    namespace: Arc<Mutex<()>>,
    /// Resolved layer stacks by path, each valid under the namespace
    /// generation it was resolved in (see [`Self::stack`]).
    stacks: Arc<IrqRwSpinLock<StackCache>>,
    /// Paths an operation is changing: their stacks are resolved afresh,
    /// never cached, until it ends.
    changing: Arc<IrqRwSpinLock<Vec<String>>>,
}

/// Resolved stacks (or why there is none) by path, with the namespace
/// generation each was resolved in.
type StackCache = BTreeMap<String, (u64, Result<Vec<LayerEntry>, FileSystemErrorKind>)>;

/// Marks some paths, and the paths under them, as changing: until it is
/// dropped their stacks are resolved afresh, since the operation may look at
/// them again after changing a layer; then it forgets their cached stacks.
/// Hold it under the namespace lock, which every stack lookup also holds.
///
/// Only changes made through the overlay are tracked: as on Linux, changing
/// a layer underneath a mounted overlay is not supported.
struct ForgetStacks<'a> {
    overlay: &'a OverlayFS,
    paths: Vec<String>,
}

impl<'a> ForgetStacks<'a> {
    fn new(overlay: &'a OverlayFS) -> Self {
        Self {
            overlay,
            paths: Vec::new(),
        }
    }

    /// Also `name` in the directory `parent`, an overlay node.
    fn child(self, parent: &Arc<dyn VfsNode>, name: &str) -> Self {
        let Some(parent) = parent.as_any().downcast_ref::<OverlayNode>() else {
            return self;
        };
        let path = if parent.path == "/" {
            format!("/{name}")
        } else {
            format!("{}/{name}", parent.path)
        };
        self.path(&path)
    }

    fn path(mut self, path: &str) -> Self {
        self.overlay.forget_stacks(path);
        self.overlay.changing.write().push(path.to_string());
        self.paths.push(path.to_string());
        self
    }
}

impl Drop for ForgetStacks<'_> {
    fn drop(&mut self) {
        let mut changing = self.overlay.changing.write();
        for path in &self.paths {
            if let Some(index) = changing.iter().position(|marked| marked == path) {
                changing.swap_remove(index);
            }
        }
        drop(changing);
        for path in &self.paths {
            self.overlay.forget_stacks(path);
        }
    }
}

/// Whether `path` is `ancestor` or lies under it.
fn within(path: &str, ancestor: &str) -> bool {
    ancestor == "/"
        || path
            .strip_prefix(ancestor)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[derive(Default)]
struct OverlayInodeIds {
    by_path: BTreeMap<String, Arc<OverlayInode>>,
    next_id: u64,
}

struct OverlayInode {
    labels: Arc<crate::shield::file::Labels>,
    id: u64,
    /// Regular files involved in rename retain their backing inode instead of
    /// resolving their old pathname. All independently looked-up nodes share
    /// this record; retired records die with their last retained node.
    backing: IrqRwSpinLock<Option<OverlayBacking>>,
}

#[derive(Clone)]
struct OverlayBacking {
    node: Arc<dyn VfsNode>,
    fs: Arc<dyn FileSystemOperations>,
    writable: bool,
    mount: Arc<MountPoint>,
}

/// A whiteout `.wh.<name>` in a layer's directory hides `<name>` in the layers
/// below; OCI image layers mark deletions the same way.
const WHITEOUT_PREFIX: &str = ".wh.";
/// A directory holding this does not merge with the layers below it.
const OPAQUE: &str = ".wh..wh..opq";

/// One layer's entry at an overlay path.
#[derive(Clone)]
struct LayerEntry {
    /// The layer: 0 is the upper layer when there is one, then the lower
    /// layers in priority order.
    layer: usize,
    node: Arc<dyn VfsNode>,
    mount: Arc<MountPoint>,
}

impl OverlayInode {
    fn new(id: u64) -> Arc<Self> {
        Arc::new(Self {
            id,
            labels: crate::shield::file::Labels::new(),
            backing: IrqRwSpinLock::new(None),
        })
    }
}

/// A composite node that represents a file/directory across overlay layers
///
/// OverlayNode serves as a virtual representation of a file or directory that
/// may exist in one or more layers of the overlay filesystem. It handles the
/// resolution of operations across these layers according to overlay semantics.
///
/// ## Design
///
/// Each OverlayNode initially resolves its path through the overlay layers.
/// Regular files involved in rename share a retained backing-inode record, so
/// their original path cannot redirect an old node to replacement content.
/// Directories remain path-based and cannot be renamed by this driver.
/// A node's link to its overlay. Nodes the overlay hands out keep it alive;
/// its own root node, which it holds, must not.
#[derive(Clone)]
enum FsLink {
    Strong(Arc<OverlayFS>),
    Weak(alloc::sync::Weak<OverlayFS>),
}

impl FsLink {
    fn get(&self) -> Option<Arc<OverlayFS>> {
        match self {
            FsLink::Strong(fs) => Some(fs.clone()),
            FsLink::Weak(fs) => fs.upgrade(),
        }
    }
}

pub struct OverlayNode {
    /// Node name
    name: String,
    /// Reference to overlay filesystem
    overlay_fs: IrqRwSpinLock<Option<FsLink>>,
    /// Path in the overlay
    path: String,
    /// File type (resolved from layers)
    file_type: FileType,
    /// File ID
    inode: Arc<OverlayInode>,
}

impl OverlayNode {
    fn new(name: String, path: String, file_type: FileType, inode: Arc<OverlayInode>) -> Arc<Self> {
        Arc::new(Self {
            name,
            overlay_fs: IrqRwSpinLock::new(None),
            path,
            file_type,
            inode,
        })
    }

    pub fn set_overlay_fs(&self, fs: Arc<OverlayFS>) {
        *self.overlay_fs.write() = Some(FsLink::Strong(fs));
    }

    /// The overlay this node belongs to, while it exists.
    fn fs(&self) -> Option<Arc<OverlayFS>> {
        self.overlay_fs.read().as_ref().and_then(FsLink::get)
    }
}

impl Clone for OverlayNode {
    fn clone(&self) -> Self {
        let cloned = Self {
            name: self.name.clone(),
            overlay_fs: IrqRwSpinLock::new(None),
            path: self.path.clone(),
            file_type: self.file_type.clone(),
            inode: self.inode.clone(),
        };

        // Copy the overlay_fs reference if it exists
        *cloned.overlay_fs.write() = self.overlay_fs.read().clone();

        cloned
    }
}

impl VfsNode for OverlayNode {
    fn inode_security(
        &self,
    ) -> Result<Option<crate::shield::access::InodeSecurity>, FileSystemError> {
        let fs = self.fs().ok_or_else(|| {
            FileSystemError::new(FileSystemErrorKind::IoError, "Overlay unavailable")
        })?;
        let _namespace = fs.lock_namespace()?;
        let backing = self.inode.backing.read().clone();
        let node = match backing {
            Some(backing) => backing.node,
            None => fs.visible_node(&self.path)?.0,
        };
        node.inode_security()
    }

    fn get_xattr(&self, name: &[u8]) -> Result<Vec<u8>, crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        if name != scarlet_abi::shield::FILE_ACCESS_ACL {
            return Err(Error::Unsupported);
        }
        let fs = self.fs().ok_or(Error::Io)?;
        let _namespace = fs.lock_namespace().map_err(|_| Error::Io)?;
        let backing = self.inode.backing.read().clone();
        let node = match backing {
            Some(backing) => backing.node,
            None => fs.visible_node(&self.path).map_err(|_| Error::Io)?.0,
        };
        node.get_xattr(name)
    }

    fn supports_directory_notifications(&self) -> bool {
        // Directory inode IDs survive copy-up and are never reused after
        // removal. Directory rename is unsupported by this overlay driver.
        // Regular-file retained identity remains a separate capability.
        self.file_type == FileType::Directory
    }
    fn shield_labels(&self) -> Option<Arc<crate::shield::file::Labels>> {
        Some(self.inode.labels.clone())
    }
    fn owner_identity(&self) -> Option<crate::shield::identity::ActiveIdentity> {
        self.metadata()
            .ok()?
            .permissions
            .inode()
            .map(|access| access.owner)
    }
    fn set_mode(&self, mode: u32) -> Result<(), FileSystemError> {
        crate::shield::access::check_domain(self, scarlet_abi::shield::VFS_CHANGE_ATTRIBUTES)?;
        let fs = self.fs().ok_or_else(|| {
            FileSystemError::new(FileSystemErrorKind::IoError, "Overlay unavailable")
        })?;
        let _guard = fs.lock_namespace()?;
        let backing = self.inode.backing.read().clone();
        if let Some(backing) = backing {
            if backing.writable {
                return backing.node.set_mode(mode);
            }
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Detached lower inode",
            ));
        }
        let (node, writable) = fs.visible_node(&self.path)?;
        if writable {
            return node.set_mode(mode);
        }
        let metadata = node.metadata()?;
        let access = metadata
            .permissions
            .inode()
            .unwrap_or_else(|| OverlayFS::legacy_access(&metadata.file_type));
        access.check_chmod()?;
        fs.copy_up(&self.path)?;
        fs.visible_node(&self.path)?.0.set_mode(mode)
    }
    /// Timestamps change on the upper copy; a lower file is copied up first.
    fn set_times(&self, times: crate::fs::FileTimeUpdate) -> Result<(), FileSystemError> {
        crate::shield::access::check_domain(self, scarlet_abi::shield::VFS_CHANGE_ATTRIBUTES)?;
        let fs = self.fs().ok_or_else(|| {
            FileSystemError::new(FileSystemErrorKind::IoError, "Overlay unavailable")
        })?;
        let _guard = fs.lock_namespace()?;
        let backing = self.inode.backing.read().clone();
        if let Some(backing) = backing {
            if backing.writable {
                return backing.node.set_times(times);
            }
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Detached lower inode",
            ));
        }
        let (node, writable) = fs.visible_node(&self.path)?;
        if writable {
            return node.set_times(times);
        }
        fs.copy_up(&self.path)?;
        fs.visible_node(&self.path)?.0.set_times(times)
    }
    fn set_owner_identity(
        &self,
        principal: Option<crate::shield::identity::Principal>,
        group: Option<crate::shield::identity::Group>,
    ) -> Result<(), FileSystemError> {
        crate::shield::access::check_domain(self, scarlet_abi::shield::VFS_CHANGE_ATTRIBUTES)?;
        let fs = self.fs().ok_or_else(|| {
            FileSystemError::new(FileSystemErrorKind::IoError, "Overlay unavailable")
        })?;
        let _guard = fs.lock_namespace()?;
        let backing = self.inode.backing.read().clone();
        if let Some(backing) = backing {
            if backing.writable {
                return backing.node.set_owner_identity(principal, group);
            }
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Detached lower inode",
            ));
        }
        let (node, writable) = fs.visible_node(&self.path)?;
        if !writable {
            let metadata = node.metadata()?;
            let access = metadata
                .permissions
                .inode()
                .unwrap_or_else(|| OverlayFS::legacy_access(&metadata.file_type));
            let authorized = crate::task::mytask().is_some_and(|task| {
                task.credentials
                    .read()
                    .permits_owner_change(access.owner, principal, group)
            });
            if !authorized {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::PermissionDenied,
                    "Owner change denied",
                ));
            }
            fs.copy_up(&self.path)?;
            return fs
                .visible_node(&self.path)?
                .0
                .set_owner_identity(principal, group);
        }
        node.set_owner_identity(principal, group)
    }

    fn id(&self) -> u64 {
        self.inode.id
    }

    fn filesystem(&self) -> Option<alloc::sync::Weak<dyn FileSystemOperations>> {
        self.overlay_fs.read().as_ref().map(|link| match link {
            FsLink::Strong(fs) => Arc::downgrade(fs) as alloc::sync::Weak<dyn FileSystemOperations>,
            FsLink::Weak(fs) => fs.clone() as alloc::sync::Weak<dyn FileSystemOperations>,
        })
    }

    /// The type the node was resolved with. A path can come to show an
    /// object of another type, but that takes a new lookup and so a new
    /// node, as a Linux inode keeps its type; this answers the path walk's
    /// is_directory/is_symlink without computing the full metadata.
    fn file_type(&self) -> Result<FileType, FileSystemError> {
        Ok(self.file_type.clone())
    }

    fn metadata(&self) -> Result<FileMetadata, FileSystemError> {
        let fs = self.fs();
        if let Some(fs) = fs {
            let _namespace = fs.lock_namespace()?;
            let backing = self.inode.backing.read().clone();
            if let Some(backing) = backing {
                let mut metadata = backing.node.metadata()?;
                metadata.file_id = self.inode.id;
                Ok(metadata)
            } else {
                fs.get_metadata_for_path(&self.path)
            }
        } else {
            Err(FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "No filesystem reference",
            ))
        }
    }

    fn read_link(&self) -> Result<String, FileSystemError> {
        let fs = self.fs();
        if let Some(fs) = fs {
            let _namespace = fs.lock_namespace()?;
            let backing = self.inode.backing.read().clone();
            if let Some(backing) = backing {
                backing.node.read_link()
            } else {
                fs.read_link_for_path(&self.path)
            }
        } else {
            Err(FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "No filesystem reference",
            ))
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl OverlayFS {
    /// Create a new OverlayFS instance with specified layers
    ///
    /// # Arguments
    ///
    /// * `upper` - Optional upper layer for write operations (mount point and entry)
    /// * `lower_layers` - Vector of lower layers in priority order (highest priority first)
    /// * `name` - Name identifier for this overlay filesystem
    ///
    /// # Returns
    ///
    /// Returns an `Arc<OverlayFS>` on success, or `FileSystemError` on failure
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// let overlay = OverlayFS::new(
    ///     Some((upper_mount, upper_entry)),  // Read-write upper layer
    ///     vec![
    ///         (layer1_mount, layer1_entry),   // Higher priority lower layer
    ///         (layer2_mount, layer2_entry),   // Lower priority layer
    ///     ],
    ///     "system_overlay".to_string()
    /// )?;
    /// ```
    pub fn new(
        upper: Option<(Arc<MountPoint>, Arc<VfsEntry>)>,
        lower_layers: Vec<(Arc<MountPoint>, Arc<VfsEntry>)>,
        name: String,
    ) -> Result<Arc<Self>, FileSystemError> {
        let root_node = OverlayNode::new(
            "/".to_string(),
            "/".to_string(),
            FileType::Directory,
            OverlayInode::new(1),
        );
        let overlay = Arc::new(Self {
            fs_id: FileSystemId::new(),
            upper,
            lower_layers,
            name,
            root_node: root_node.clone(),
            inode_ids: Arc::new(IrqRwSpinLock::new(OverlayInodeIds {
                by_path: BTreeMap::new(),
                next_id: 2,
            })),
            namespace: Arc::new(Mutex::new(())),
            stacks: Arc::new(IrqRwSpinLock::new(BTreeMap::new())),
            changing: Arc::new(IrqRwSpinLock::new(Vec::new())),
        });
        // The overlay holds its root node: a strong link back would keep both
        // alive, and with them the layers and all the upper layer holds.
        *root_node.overlay_fs.write() = Some(FsLink::Weak(Arc::downgrade(&overlay)));
        Ok(overlay)
    }

    fn lock_namespace(&self) -> Result<MutexGuard<'_, ()>, FileSystemError> {
        if let Some(guard) = self.namespace.try_lock() {
            return Ok(guard);
        }
        if !crate::sync::preemptible() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::Busy,
                "Overlay namespace operation would block with preemption disabled",
            ));
        }
        Ok(self.namespace.lock())
    }

    fn inode_record(&self, path: &str) -> Arc<OverlayInode> {
        if path == "/" {
            return self.root_node.inode.clone();
        }
        if let Some(inode) = self.inode_ids.read().by_path.get(path) {
            return inode.clone();
        }
        let mut ids = self.inode_ids.write();
        if let Some(inode) = ids.by_path.get(path) {
            return inode.clone();
        }
        let id = ids.next_id;
        ids.next_id = id.checked_add(1).expect("overlay inode IDs exhausted");
        let inode = OverlayInode::new(id);
        ids.by_path.insert(path.to_string(), inode.clone());
        inode
    }

    fn inode_for_path(&self, path: &str) -> u64 {
        self.inode_record(path).id
    }

    fn child_inode(&self, parent_path: &str, name: &str) -> u64 {
        let path = if parent_path == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", parent_path, name)
        };
        self.inode_for_path(&path)
    }

    fn check_directory(&self, node: &OverlayNode) -> Result<(), FileSystemError> {
        if node.file_type != FileType::Directory {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Overlay parent is not a directory",
            ));
        }
        if node.fs().map(|fs| fs.fs_id) != Some(self.fs_id) {
            return Err(FileSystemError::new(
                FileSystemErrorKind::CrossDevice,
                "Overlay parent belongs to another filesystem",
            ));
        }
        Ok(())
    }

    /// Publish an adjacent upper replacement of a regular file or symbolic
    /// link, as package managers commit files they extracted beside their
    /// final names. The callback is the one backing rename; keeping it
    /// injectable also tests its error boundary.
    fn rename_upper_regular(
        &self,
        old_parent: &Arc<dyn VfsNode>,
        old_name: &String,
        new_parent: &Arc<dyn VfsNode>,
        new_name: &String,
        publish: impl FnOnce(
            &Arc<dyn FileSystemOperations>,
            &Arc<dyn VfsNode>,
            &String,
            &String,
        ) -> Result<(), FileSystemError>,
    ) -> Result<(), FileSystemError> {
        let _change = crate::fs::vfs_v2::manager::NamespaceChange;
        let _namespace = self.lock_namespace()?;
        let _forget = ForgetStacks::new(self)
            .child(old_parent, old_name)
            .child(new_parent, new_name);
        let unsupported = || {
            FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Overlay rename supports adjacent pure-upper files and symbolic links on tmpfs only",
            )
        };
        let old = old_parent
            .as_any()
            .downcast_ref::<OverlayNode>()
            .ok_or_else(unsupported)?;
        let new = new_parent
            .as_any()
            .downcast_ref::<OverlayNode>()
            .ok_or_else(unsupported)?;
        self.check_directory(old)?;
        self.check_directory(new)?;
        for name in [old_name, new_name] {
            if name.is_empty()
                || name == "."
                || name == ".."
                || name.contains('/')
                || name.contains('\0')
                || name.starts_with(".wh.")
            {
                return Err(unsupported());
            }
        }
        if old.path != new.path {
            return Err(unsupported());
        }
        let (upper_mount, upper_root) = self.get_upper_layer()?;
        let upper_fs = Self::fs_from_mount(&upper_mount)?;
        // TmpFS replaces an entry under one parent-children lock. Other backing
        // drivers and cross-parent moves need their own atomicity validation.
        if !upper_fs.as_any().is::<super::tmpfs::TmpFS>() {
            return Err(unsupported());
        }
        // Do not cross a backing mount, even a bind mount of the same TmpFS.
        let mut upper_parent = upper_root.node();
        for component in old.path.split('/').filter(|part| !part.is_empty()) {
            upper_parent = upper_fs.lookup(&upper_parent, &component.to_string())?;
            if upper_mount.children.read().contains_key(&upper_parent.id()) {
                return Err(unsupported());
            }
        }
        for name in [old_name, new_name] {
            match upper_fs.lookup(&upper_parent, &format!(".wh.{name}")) {
                Ok(_) => return Err(unsupported()),
                Err(error) if error.kind == FileSystemErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        let child_path = |name: &str| format!("{}/{}", old.path.trim_end_matches('/'), name);
        let old_path = child_path(old_name);
        let new_path = child_path(new_name);
        let source = upper_fs.lookup(&upper_parent, old_name)?;
        if upper_mount.children.read().contains_key(&source.id()) {
            return Err(unsupported());
        }
        let source_metadata = source.metadata()?;
        let renameable = |file_type: &FileType| {
            matches!(file_type, FileType::RegularFile | FileType::SymbolicLink(_))
        };
        // A hard-linked source may move: its names share one inode record
        // (see create_hardlink), so the backing set below serves them all.
        if !renameable(&source_metadata.file_type) {
            return Err(unsupported());
        }
        // Moving an upper override would expose its lower source. Whiteout
        // publication is deliberately outside this bounded implementation.
        for (mount, root) in &self.lower_layers {
            match self.resolve_in_layer(mount, root, &old_path) {
                Ok(_) => return Err(unsupported()),
                Err(error) if error.kind == FileSystemErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if old_name == new_name {
            return Ok(());
        }
        let mut destination = match upper_fs.lookup(&upper_parent, new_name) {
            Ok(node) => Some(OverlayBacking {
                node,
                fs: upper_fs.clone(),
                writable: true,
                mount: upper_mount.clone(),
            }),
            Err(error) if error.kind == FileSystemErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if destination.is_none() {
            match self.visible(&new_path) {
                Ok(entry) => {
                    let fs = entry
                        .node
                        .filesystem()
                        .and_then(|fs| fs.upgrade())
                        .ok_or_else(unsupported)?;
                    destination = Some(OverlayBacking {
                        node: entry.node,
                        fs,
                        writable: false,
                        mount: entry.mount,
                    });
                }
                Err(error) if error.kind == FileSystemErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if let Some(backing) = &destination {
            if backing.writable && upper_mount.children.read().contains_key(&backing.node.id()) {
                return Err(unsupported());
            }
            let metadata = backing.node.metadata()?;
            if !renameable(&metadata.file_type) || metadata.link_count != 1 {
                return Err(unsupported());
            }
        }
        let source_inode = self.inode_record(&old_path);
        let destination_inode = destination.as_ref().map(|_| self.inode_record(&new_path));
        // No copy-up, whiteout, truncation, or overlay identity mutation precedes
        // this publication. An error leaves both namespace entries untouched.
        publish(&upper_fs, &upper_parent, old_name, new_name)?;
        *source_inode.backing.write() = Some(OverlayBacking {
            node: source,
            fs: upper_fs,
            writable: true,
            mount: upper_mount.clone(),
        });
        if let (Some(inode), Some(backing)) = (destination_inode, destination) {
            *inode.backing.write() = Some(backing);
        }
        let mut ids = self.inode_ids.write();
        ids.by_path.remove(&old_path);
        ids.by_path.insert(new_path, source_inode);
        Ok(())
    }

    /// Create a new OverlayFS from VFS paths
    ///
    /// This is a convenience method that resolves VFS paths to create an overlay.
    /// This approach follows the "normal filesystem" pattern - create the overlay
    /// instance, then mount it like any other filesystem.
    ///
    /// # Arguments
    /// * `vfs_manager` - VFS manager to resolve paths in
    /// * `upper_path` - Optional path for the upper (writable) layer
    /// * `lower_paths` - Vector of paths for lower (read-only) layers
    /// * `name` - Name for the overlay instance
    ///
    /// # Example
    /// ```rust,no_run
    /// // Create overlay from paths
    /// let overlay = OverlayFS::new_from_paths(
    ///     &vfs_manager,
    ///     Some("/tmp/overlay"),           // Upper layer
    ///     vec!["/system", "/base"],       // Lower layers
    ///     "container_overlay"
    /// )?;
    ///
    /// // Mount like any other filesystem
    /// vfs_manager.mount(overlay, "/merged", 0)?;
    /// ```
    pub fn new_from_paths(
        vfs_manager: &crate::fs::vfs_v2::manager::VfsManager,
        upper_path: Option<&str>,
        lower_paths: Vec<&str>,
        name: &str,
    ) -> Result<Arc<Self>, FileSystemError> {
        // Resolve upper layer if provided
        let upper = if let Some(path) = upper_path {
            let (entry, mount) = vfs_manager.mount_tree.resolve_path(path)?;
            Some((mount, entry))
        } else {
            None
        };

        // Resolve lower layers
        let mut lower_layers = Vec::new();
        for path in lower_paths {
            let (entry, mount) = vfs_manager.mount_tree.resolve_path(path)?;
            lower_layers.push((mount, entry));
        }

        // Create overlay with resolved layers
        Self::new(upper, lower_layers, name.to_string())
    }

    /// Create a new OverlayFS from paths across multiple VFS managers (Cross-VFS)
    ///
    /// This method enables true cross-VFS overlays where upper and lower layers
    /// can come from completely different VFS manager instances. This is perfect
    /// for container scenarios where the base system is in one VFS and the
    /// container overlay is in another.
    ///
    /// # Arguments
    /// * `upper_vfs_and_path` - Optional tuple of (vfs_manager, path) for upper layer
    /// * `lower_vfs_and_paths` - Vector of (vfs_manager, path) tuples for lower layers
    /// * `name` - Name for the overlay instance
    ///
    /// # Example
    /// ```rust,no_run
    /// // Cross-VFS overlay: base system from global VFS, overlay in container VFS
    /// let base_vfs = get_global_vfs_manager();
    /// let container_vfs = VfsManager::new();
    ///
    /// let overlay = OverlayFS::new_from_paths_and_vfs(
    ///     Some((&container_vfs, "/upper")),       // Upper in container VFS
    ///     vec![
    ///         (&base_vfs, "/system"),              // Base system from global VFS
    ///         (&container_vfs, "/config"),         // Config from container VFS
    ///     ],
    ///     "cross_vfs_overlay"
    /// )?;
    ///
    /// // Mount in container VFS like any other filesystem
    /// container_vfs.mount(overlay, "/merged", 0)?;
    /// ```
    pub fn new_from_paths_and_vfs(
        upper_vfs_and_path: Option<(&Arc<VfsManager>, &str)>,
        lower_vfs_and_paths: Vec<(&Arc<VfsManager>, &str)>,
        name: &str,
    ) -> Result<Arc<Self>, FileSystemError> {
        // Resolve upper layer from its VFS
        let upper = if let Some((upper_vfs, upper_path)) = upper_vfs_and_path {
            let (entry, mount) = upper_vfs.mount_tree.resolve_path(upper_path)?;
            Some((mount, entry))
        } else {
            None
        };

        // Resolve lower layers from their respective VFS managers
        let mut lower_layers = Vec::new();
        for (lower_vfs, lower_path) in lower_vfs_and_paths {
            let (entry, mount) = lower_vfs.mount_tree.resolve_path(lower_path)?;
            lower_layers.push((mount, entry));
        }

        // Create overlay - the internal implementation already supports cross-VFS!
        Self::new(upper, lower_layers, name.to_string())
    }

    /// Get FileSystemOperations from MountPoint
    ///
    /// Helper method to extract the filesystem operations from a mount point.
    /// This is used internally to access the underlying filesystem operations
    /// for each layer.
    fn fs_from_mount(
        mount: &Arc<MountPoint>,
    ) -> Result<Arc<dyn FileSystemOperations>, FileSystemError> {
        let filesystem = mount.root.node().filesystem().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::BrokenFileSystem,
                "Mount point has no filesystem",
            )
        })?;

        let fs_ops = filesystem.upgrade().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::BrokenFileSystem,
                "Filesystem operations are no longer available",
            )
        })?;

        Ok(fs_ops)
    }

    /// The layers' roots, upper first, down to the first one marked opaque.
    fn root_stack(&self) -> Result<Vec<LayerEntry>, FileSystemError> {
        let mut stack = Vec::new();
        for (layer, (mount, root)) in self
            .upper
            .iter()
            .chain(self.lower_layers.iter())
            .enumerate()
        {
            let entry = LayerEntry {
                layer,
                node: root.node(),
                mount: mount.clone(),
            };
            let opaque = Self::layer_has(&entry, OPAQUE)?;
            stack.push(entry);
            if opaque {
                break;
            }
        }
        Ok(stack)
    }

    /// What `path` shows: the layers' entries for it, topmost first.
    ///
    /// The first entry is what the overlay shows at `path`; when it is a
    /// directory, the rest are the directories it merges with. Each component
    /// is resolved in the directories its parent merges, top to bottom. In
    /// each, the layers below the one that holds
    /// - a non-directory of that name,
    /// - a directory of that name marked opaque (`.wh..wh..opq`), or
    /// - a whiteout of that name (`.wh.<name>`) and no entry
    /// do not contribute, as OCI image layers are stacked. A name starting
    /// with `.wh.` is never visible.
    /// The entries at `path` of every layer the overlay shows there, top
    /// first. Resolution walks each layer from its root, and exec alone
    /// resolves the same paths many times, so results are kept until the
    /// namespace changes (anywhere: layers can change through other aliases).
    fn stack(&self, path: &str) -> Result<Vec<LayerEntry>, FileSystemError> {
        const LIMIT: usize = 16384;
        // Changes through the overlay forget the stacks they touch; a mount
        // anywhere can change what a layer path resolves to.
        let generation = crate::fs::vfs_v2::manager::mount_generation();
        if self
            .changing
            .read()
            .iter()
            .any(|changing| within(path, changing))
        {
            return self.resolve_stack(path);
        }
        if let Some((cached, result)) = self.stacks.read().get(path)
            && *cached == generation
        {
            return result
                .clone()
                .map_err(|kind| FileSystemError::new(kind, "No visible overlay entry"));
        }
        let result = self.resolve_stack(path);
        let keep = match &result {
            Ok(stack) => Some(Ok(stack.clone())),
            Err(error)
                if matches!(
                    error.kind,
                    FileSystemErrorKind::NotFound | FileSystemErrorKind::NotADirectory
                ) =>
            {
                Some(Err(error.kind))
            }
            Err(_) => None,
        };
        if let Some(keep) = keep {
            let mut stacks = self.stacks.write();
            if stacks.len() >= LIMIT {
                // Results of an older generation are dead weight; past them,
                // drop an eighth of the rest after this path rather than all,
                // so that a walk over more paths than fit keeps most of them.
                stacks.retain(|_, (cached, _)| *cached == generation);
                if stacks.len() >= LIMIT {
                    let doomed: Vec<String> = stacks
                        .range::<str, _>((
                            core::ops::Bound::Excluded(path),
                            core::ops::Bound::Unbounded,
                        ))
                        .chain(stacks.iter())
                        .map(|(key, _)| key.clone())
                        .take(LIMIT / 8)
                        .collect();
                    for key in doomed {
                        stacks.remove(&key);
                    }
                }
            }
            stacks.insert(path.to_string(), (generation, keep));
        }
        result
    }

    /// Drop the cached stacks of `path` and of every path under it.
    fn forget_stacks(&self, path: &str) {
        let mut stacks = self.stacks.write();
        if path == "/" {
            stacks.clear();
            return;
        }
        stacks.remove(path);
        let prefix = format!("{path}/");
        let doomed: Vec<String> = stacks
            .range::<str, _>((
                core::ops::Bound::Included(prefix.as_str()),
                core::ops::Bound::Unbounded,
            ))
            .map(|(key, _)| key)
            .take_while(|key| key.starts_with(&prefix))
            .cloned()
            .collect();
        for key in doomed {
            stacks.remove(&key);
        }
    }

    /// Resolve `path`'s stack from its parent's, itself cached: a lookup
    /// under a known directory (each entry of a listing, each file of a
    /// tree) resolves one component, not all of them again.
    fn resolve_stack(&self, path: &str) -> Result<Vec<LayerEntry>, FileSystemError> {
        let trimmed = path.trim_end_matches('/');
        let Some((parent, name)) = trimmed.rsplit_once('/') else {
            return self.root_stack();
        };
        if name.is_empty() {
            return self.root_stack();
        }
        let parent = self.stack(if parent.is_empty() { "/" } else { parent })?;
        if parent[0].node.file_type()? != FileType::Directory {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Overlay path component is not a directory",
            ));
        }
        self.child_stack(&parent, name)
    }

    /// The entries for `name` in the directories of `parents`, a stack.
    fn child_stack(
        &self,
        parents: &[LayerEntry],
        name: &str,
    ) -> Result<Vec<LayerEntry>, FileSystemError> {
        let mut children = Vec::new();
        if !name.starts_with(WHITEOUT_PREFIX) {
            for parent in parents {
                match Self::layer_lookup(parent, name) {
                    Ok(child) => {
                        if child.node.file_type()? != FileType::Directory {
                            // A non-directory shows only from the top and
                            // hides everything of the name below it.
                            if children.is_empty() {
                                children.push(child);
                            }
                            break;
                        }
                        let opaque = Self::layer_has(&child, OPAQUE)?;
                        children.push(child);
                        if opaque {
                            break;
                        }
                    }
                    Err(error)
                        if matches!(
                            error.kind,
                            FileSystemErrorKind::NotFound | FileSystemErrorKind::NotADirectory
                        ) =>
                    {
                        if Self::layer_has(parent, &format!("{WHITEOUT_PREFIX}{name}"))? {
                            break;
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        if children.is_empty() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotFound,
                "No visible overlay entry",
            ));
        }
        Ok(children)
    }

    /// `name` in the directory `parent` of one layer, across a mount on it.
    fn layer_lookup(parent: &LayerEntry, name: &str) -> Result<LayerEntry, FileSystemError> {
        let fs = Self::node_fs(&parent.node)?;
        let node = fs.lookup(&parent.node, &name.to_string())?;
        let child_mount = parent.mount.children.read().get(&node.id()).cloned();
        Ok(match child_mount {
            Some(mount) => LayerEntry {
                layer: parent.layer,
                node: mount.root.node(),
                mount,
            },
            None => LayerEntry {
                layer: parent.layer,
                node,
                mount: parent.mount.clone(),
            },
        })
    }

    /// Whether the directory `parent` of one layer holds `name`.
    fn layer_has(parent: &LayerEntry, name: &str) -> Result<bool, FileSystemError> {
        match Self::node_fs(&parent.node)?.lookup(&parent.node, &name.to_string()) {
            Ok(_) => Ok(true),
            Err(error)
                if matches!(
                    error.kind,
                    FileSystemErrorKind::NotFound | FileSystemErrorKind::NotADirectory
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn node_fs(node: &Arc<dyn VfsNode>) -> Result<Arc<dyn FileSystemOperations>, FileSystemError> {
        node.filesystem()
            .and_then(|fs| fs.upgrade())
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::NotSupported, "Node has no filesystem")
            })
    }

    fn is_upper(&self, entry: &LayerEntry) -> bool {
        self.upper.is_some() && entry.layer == 0
    }

    /// The entry the overlay shows at `path`.
    fn visible(&self, path: &str) -> Result<LayerEntry, FileSystemError> {
        Ok(self.stack(path)?.swap_remove(0))
    }

    /// The node the overlay shows at `path`, and whether it is in the upper
    /// layer.
    fn visible_node(&self, path: &str) -> Result<(Arc<dyn VfsNode>, bool), FileSystemError> {
        let entry = self.visible(path)?;
        let upper = self.is_upper(&entry);
        Ok((entry.node, upper))
    }

    /// The names and types the directory at `path` lists: every layer the
    /// directory merges, top to bottom, less the names a higher layer's
    /// whiteouts hide and the whiteouts themselves.
    fn merged_entries(&self, path: &str) -> Result<Vec<(String, FileType)>, FileSystemError> {
        let stack = self.stack(path)?;
        if stack[0].node.file_type()? != FileType::Directory {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Overlay path is not a directory",
            ));
        }
        let mut seen = BTreeSet::new();
        let mut entries = Vec::new();
        for directory in &stack {
            let mut hidden = Vec::new();
            for entry in Self::node_fs(&directory.node)?.readdir(&directory.node)? {
                if entry.name == "." || entry.name == ".." {
                    continue;
                }
                // A whiteout hides its name in the layers below this one.
                if let Some(name) = entry.name.strip_prefix(WHITEOUT_PREFIX) {
                    hidden.push(name.to_string());
                    continue;
                }
                if seen.insert(entry.name.clone()) {
                    entries.push((entry.name, entry.file_type));
                }
            }
            seen.extend(hidden);
        }
        Ok(entries)
    }

    fn legacy_access(kind: &FileType) -> InodeAccess {
        use crate::shield::identity::{ActiveIdentity, Group, Principal};
        InodeAccess {
            owner: ActiveIdentity {
                principal: Principal(0),
                group: Group(0),
            },
            mode: if *kind == FileType::Directory {
                0o755
            } else {
                0o644
            },
        }
    }

    fn get_metadata_for_path(&self, path: &str) -> Result<FileMetadata, FileSystemError> {
        let mut metadata = self.visible_node(path)?.0.metadata()?;
        metadata.file_id = self.inode_for_path(path);
        Ok(metadata)
    }

    /// Read the target of a symbolic link at the specified path
    ///
    /// This method searches through the overlay layers to find a symbolic link
    /// at the given path and returns its target. It follows the same priority
    /// order as other operations: upper layer first, then lower layers.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to the symbolic link to read
    ///
    /// # Returns
    ///
    /// Returns the target path of the symbolic link, or an error if the path
    /// is not found or is not a symbolic link.
    fn read_link_for_path(&self, path: &str) -> Result<String, FileSystemError> {
        self.visible(path)?.node.read_link()
    }

    /// Resolve a path in a specific layer, starting from the given node
    ///
    /// This method performs path resolution within a single overlay layer,
    /// handling mount boundary crossings correctly. It walks down the path
    /// components, following mount points as needed.
    ///
    /// # Arguments
    ///
    /// * `mount` - The mount point to start resolution from
    /// * `entry` - The VFS entry to start resolution from  
    /// * `path` - The path to resolve (relative to the entry)
    ///
    /// # Returns
    ///
    /// Returns the resolved VfsNode, or an error if the path cannot be resolved
    /// in this layer.
    fn resolve_in_layer(
        &self,
        mount: &Arc<MountPoint>,
        entry: &Arc<VfsEntry>,
        path: &str,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        self.resolve_in_layer_with_mount(mount, entry, path)
            .map(|(node, _)| node)
    }

    fn resolve_in_layer_with_mount(
        &self,
        mount: &Arc<MountPoint>,
        entry: &Arc<VfsEntry>,
        path: &str,
    ) -> Result<(Arc<dyn VfsNode>, Arc<MountPoint>), FileSystemError> {
        let mut current_mount = mount.clone();
        let mut current_node = entry.node();

        let parts: Vec<&str> = path
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            return Ok((current_node, current_mount));
        }

        for part in parts {
            let current_fs = current_node
                .filesystem()
                .and_then(|w| w.upgrade())
                .ok_or_else(|| {
                    FileSystemError::new(
                        FileSystemErrorKind::NotSupported,
                        "Node has no filesystem",
                    )
                })?;

            let next_node = current_fs.lookup(&current_node, &part.to_string())?;

            let child_mount_opt = current_mount.children.read().get(&next_node.id()).cloned();

            if let Some(child_mount) = child_mount_opt {
                current_mount = child_mount.clone();
                current_node = child_mount.root.node();
            } else {
                current_node = next_node;
            }
        }

        Ok((current_node, current_mount))
    }

    fn open_backing(
        node: Arc<dyn VfsNode>,
        mount: Arc<MountPoint>,
        flags: u32,
    ) -> Result<Arc<dyn FileObject>, FileSystemError> {
        VfsManager::check_device_open(&mount, &node.file_type()?)?;
        let fs = node.filesystem().and_then(|f| f.upgrade()).ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Missing backing filesystem",
            )
        })?;
        let inner = fs.open(&node, flags)?;
        let entry = VfsEntry::new(None, "overlay-backing".to_string(), node);
        Ok(Arc::new(crate::fs::vfs_v2::core::VfsFileObject::new(
            inner,
            entry,
            mount,
            "overlay-backing".to_string(),
            flags,
            crate::shield::access::FileGrant::for_backing(flags)?,
        )))
    }

    /// Get upper layer, error if not available
    ///
    /// Returns the upper layer mount point and entry, or an error if the
    /// overlay filesystem is read-only (no upper layer configured).
    /// This is used by write operations that require an upper layer.
    ///
    /// # Returns
    ///
    /// Returns (MountPoint, VfsEntry) tuple for upper layer, or PermissionDenied
    /// error if no upper layer is available.
    fn get_upper_layer(&self) -> Result<(Arc<MountPoint>, Arc<VfsEntry>), FileSystemError> {
        self.upper.as_ref().map(|fs| fs.clone()).ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::PermissionDenied,
                "Overlay is read-only (no upper layer)",
            )
        })
    }

    /// Create a whiteout file to hide a file from lower layers
    fn create_whiteout(&self, path: &str) -> Result<(), FileSystemError> {
        let upper = self.get_upper_layer()?;
        let whiteout_name = format!(".wh.{}", path.split('/').last().unwrap_or(path));
        let parent_path = if let Some(pos) = path.rfind('/') {
            &path[..pos]
        } else {
            "/"
        };
        let whiteout_path = if parent_path == "/" {
            format!("/{}", whiteout_name)
        } else {
            format!("{}/{}", parent_path, whiteout_name)
        };
        // Create parent directories if needed
        self.ensure_parent_dirs(&whiteout_path)?;
        let parent_node = self.resolve_in_layer(&upper.0, &upper.1, parent_path)?;
        let fs = Self::fs_from_mount(&upper.0)?;
        match fs.create(&parent_node, &whiteout_name, FileType::RegularFile, 0o644) {
            Ok(_) => Ok(()),
            Err(error) if error.kind == FileSystemErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Perform copy-up operation: copy a file from lower layer to upper layer
    fn copy_up(&self, path: &str) -> Result<(), FileSystemError> {
        let upper = self.get_upper_layer()?;
        let upper_fs = Self::fs_from_mount(&upper.0)?;
        let (lower, writable) = self.visible_node(path)?;
        if writable {
            return Ok(());
        }
        // The path will show the upper copy, however far this gets.
        let _forget = ForgetStacks::new(self).path(path);
        use crate::fs::vfs_v2::xattr::Error;
        let acl = match lower.get_xattr(scarlet_abi::shield::FILE_ACCESS_ACL) {
            Ok(value) => Some(value),
            Err(Error::Missing | Error::Unsupported) => None,
            Err(_) => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::IoError,
                    "Lower ACL unavailable",
                ));
            }
        };
        let metadata = lower.metadata()?;
        if metadata.permissions.inode().is_some() && !upper_fs.preserves_creation_access() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Upper filesystem cannot preserve inode permissions",
            ));
        }
        let access = metadata
            .permissions
            .inode()
            .unwrap_or_else(|| OverlayFS::legacy_access(&metadata.file_type));
        let source = if metadata.file_type == FileType::RegularFile {
            let lower_fs = lower
                .filesystem()
                .and_then(|weak| weak.upgrade())
                .ok_or_else(|| {
                    FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Lower filesystem unavailable",
                    )
                })?;
            Some(lower_fs.open(&lower, 0)?)
        } else {
            None
        };
        self.ensure_parent_dirs(path)?;
        let (parent_path, filename) = path.rsplit_once('/').ok_or_else(|| {
            FileSystemError::new(FileSystemErrorKind::InvalidPath, "Invalid overlay path")
        })?;
        let parent = self.resolve_in_layer(&upper.0, &upper.1, parent_path)?;
        let name = filename.to_string();
        let node = upper_fs.create_labeled(
            &parent,
            &name,
            metadata.file_type,
            access,
            None,
            acl.as_deref(),
        )?;
        // The path now shows the upper copy.
        crate::fs::vfs_v2::manager::namespace_changed();
        if let Some(source) = source {
            let copy = (|| {
                let dest = upper_fs.open(&node, 1)?;
                let mut buffer = alloc::vec![0u8; crate::environment::PAGE_SIZE];
                loop {
                    let count = match source.read(&mut buffer) {
                        Ok(0) | Err(StreamError::EndOfStream) => return Ok(()),
                        Ok(count) => count,
                        Err(_) => {
                            return Err(FileSystemError::new(
                                FileSystemErrorKind::IoError,
                                "Copy-up read failed",
                            ));
                        }
                    };
                    let mut copied = 0;
                    while copied < count {
                        match dest.write(&buffer[copied..count]) {
                            Ok(n) if n > 0 && n <= count - copied => copied += n,
                            _ => {
                                return Err(FileSystemError::new(
                                    FileSystemErrorKind::IoError,
                                    "Copy-up write failed",
                                ));
                            }
                        }
                    }
                }
            })();
            if let Err(error) = copy {
                upper_fs.remove(&parent, &name)?;
                return Err(error);
            }
        }
        Ok(())
    }

    fn ensure_parent_dirs(&self, path: &str) -> Result<(), FileSystemError> {
        if let Some((parent, _)) = path.rsplit_once('/')
            && !parent.is_empty()
        {
            self.copy_up(parent)?;
        }
        Ok(())
    }

    /// Create an OverlayFS from an option string
    /// example: option = Some("upper=tmpfs,lower=cpiofs")
    pub fn create_from_option_string(
        _option: Option<&str>,
        upper: Option<(Arc<MountPoint>, Arc<VfsEntry>)>,
        lower_layers: Vec<(Arc<MountPoint>, Arc<VfsEntry>)>,
    ) -> Arc<dyn FileSystemOperations> {
        // Parse options if provided
        let name = "overlayfs".to_string();
        OverlayFS::new(upper, lower_layers, name).expect("Failed to create OverlayFS")
            as Arc<dyn FileSystemOperations>
    }
}

/// The overlay node behind `node`, which this filesystem made.
fn overlay_node(node: &Arc<dyn VfsNode>) -> Result<&OverlayNode, FileSystemError> {
    node.as_any().downcast_ref::<OverlayNode>().ok_or_else(|| {
        FileSystemError::new(
            FileSystemErrorKind::NotSupported,
            "Invalid node type for OverlayFS",
        )
    })
}

impl FileSystemOperations for OverlayFS {
    fn preserves_creation_access(&self) -> bool {
        self.upper
            .as_ref()
            .and_then(|(mount, _)| Self::fs_from_mount(mount).ok())
            .is_some_and(|fs| fs.preserves_creation_access())
    }

    fn fs_id(&self) -> FileSystemId {
        self.fs_id
    }

    fn lookup(
        &self,
        parent_node: &Arc<dyn VfsNode>,
        name: &String,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        let _namespace = self.lock_namespace()?;
        let overlay_parent = parent_node
            .as_any()
            .downcast_ref::<OverlayNode>()
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Invalid node type for OverlayFS",
                )
            })?;

        self.check_directory(overlay_parent)?;
        let child_path = if overlay_parent.path == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", overlay_parent.path, name)
        };

        // Handle special directory entries
        if name == "." {
            return Ok(parent_node.clone());
        }
        if name == ".." {
            let parent_path = if let Some(pos) = overlay_parent.path.rfind('/') {
                if pos == 0 {
                    "/"
                } else {
                    &overlay_parent.path[..pos]
                }
            } else {
                "/"
            };
            let parent_name = parent_path.split('/').last().unwrap_or("/");
            let parent_inode = self.inode_record(parent_path);
            let node = OverlayNode::new(
                parent_name.to_string(),
                parent_path.to_string(),
                FileType::Directory,
                parent_inode,
            );
            if let Some(ref fs) = overlay_parent.fs() {
                node.set_overlay_fs(Arc::clone(fs));
            }
            return Ok(node);
        }

        // The node needs only the visible object's type, not its metadata.
        let file_type = self.visible_node(&child_path)?.0.file_type()?;
        let node = OverlayNode::new(
            name.clone(),
            child_path.clone(),
            file_type,
            self.inode_record(&child_path),
        );
        if let Some(ref fs) = overlay_parent.fs() {
            node.set_overlay_fs(Arc::clone(fs));
        }
        Ok(node)
    }

    fn open(
        &self,
        overlay_node: &Arc<dyn VfsNode>,
        flags: u32,
    ) -> Result<Arc<dyn FileObject>, FileSystemError> {
        let _namespace = self.lock_namespace()?;
        // Downcast to OverlayNode
        let overlay_node_ref = overlay_node
            .as_any()
            .downcast_ref::<OverlayNode>()
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Invalid node type for OverlayFS",
                )
            })?;

        let backing = overlay_node_ref.inode.backing.read().clone();
        if let Some(backing) = backing {
            if !backing.writable && ((flags & 0x3) != 0 || (flags & 0x200) != 0) {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::PermissionDenied,
                    "Cannot modify a replaced lower-layer inode",
                ));
            }
            return Self::open_backing(backing.node, backing.mount, flags);
        }

        // Get metadata using path instead of node metadata to avoid filesystem reference issues
        let metadata = self.get_metadata_for_path(&overlay_node_ref.path)?;

        // If this is a directory, return OverlayDirectoryObject
        if metadata.file_type == FileType::Directory {
            return Ok(Arc::new(OverlayDirectoryObject::new(
                Arc::new(self.clone()),
                overlay_node_ref.path.clone(),
            )));
        }

        // Writing to a file only a lower layer holds copies it up first.
        let is_write_operation = (flags & 0x3) != 0; // O_WRONLY=1, O_RDWR=2
        let mut entry = self.visible(&overlay_node_ref.path)?;
        if is_write_operation && !self.is_upper(&entry) {
            self.copy_up(&overlay_node_ref.path)?;
            entry = self.visible(&overlay_node_ref.path)?;
            if !self.is_upper(&entry) {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::PermissionDenied,
                    "Cannot write to read-only overlay",
                ));
            }
        }
        Self::open_backing(entry.node, entry.mount, flags)
    }

    fn create(
        &self,
        parent_node: &Arc<dyn VfsNode>,
        name: &String,
        file_type: FileType,
        mode: u32,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        let _change = crate::fs::vfs_v2::manager::NamespaceChange;
        self.create_labeled(
            parent_node,
            name,
            file_type,
            InodeAccess::for_creation(mode),
            None,
            None,
        )
    }
    fn create_labeled(
        &self,
        parent_node: &Arc<dyn VfsNode>,
        name: &String,
        file_type: FileType,
        access: InodeAccess,
        label: Option<&crate::shield::file::CreateContext>,
        acl: Option<&[u8]>,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        let _change = crate::fs::vfs_v2::manager::NamespaceChange;
        let _namespace = self.lock_namespace()?;
        let _forget = ForgetStacks::new(self).child(parent_node, name);
        let upper = self.get_upper_layer()?;
        let upper_fs = Self::fs_from_mount(&upper.0)?;
        let overlay_parent = parent_node
            .as_any()
            .downcast_ref::<OverlayNode>()
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Invalid node type for OverlayFS",
                )
            })?;
        self.check_directory(overlay_parent)?;
        let child_path = if overlay_parent.path == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", overlay_parent.path, name)
        };
        if name.starts_with(WHITEOUT_PREFIX) {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidPath,
                "Overlay names cannot start with .wh.",
            ));
        }
        // Creation is exclusive in the merged namespace, not only in upper.
        // In particular, mkdir must not shadow a packaged lower directory:
        // callers such as archive extraction rely on AlreadyExists to preserve
        // its contents. Check before copying parents or changing whiteouts.
        match self.stack(&child_path) {
            Ok(_) => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::AlreadyExists,
                    "Entry already exists in overlay",
                ));
            }
            // A parent hidden by an upper directory can be a regular file in
            // a lower layer; it has no child to collide with.
            Err(error)
                if matches!(
                    error.kind,
                    FileSystemErrorKind::NotFound | FileSystemErrorKind::NotADirectory
                ) => {}
            Err(error) => return Err(error),
        }
        // Ensure parent exists in upper layer (copy-up if needed)
        if !self.is_upper(&self.visible(&overlay_parent.path)?) {
            self.copy_up(&overlay_parent.path)?;
        }
        let upper_parent = self.resolve_in_layer(&upper.0, &upper.1, &overlay_parent.path)?;
        // An upper whiteout of the name hides it in the lower layers. The new
        // entry shows over it; a new directory must also not merge with what
        // the whiteout hid, so it is made opaque before the whiteout goes.
        let whiteout = format!("{WHITEOUT_PREFIX}{name}");
        let whiteouted = match upper_fs.lookup(&upper_parent, &whiteout) {
            Ok(_) => true,
            Err(error) if error.kind == FileSystemErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        let new_node =
            upper_fs.create_labeled(&upper_parent, name, file_type, access, label, acl)?;
        if whiteouted {
            if new_node.file_type()? == FileType::Directory {
                if let Err(error) =
                    upper_fs.create(&new_node, &OPAQUE.to_string(), FileType::RegularFile, 0o644)
                {
                    let _ = upper_fs.remove(&upper_parent, name);
                    return Err(error);
                }
            }
            // Left in place, the whiteout hides nothing the new entry does not.
            let _ = upper_fs.remove(&upper_parent, &whiteout);
        }

        // Return overlay node
        let metadata = new_node.metadata()?;
        let inode = self.inode_record(&child_path);
        let overlay_node = OverlayNode::new(name.clone(), child_path, metadata.file_type, inode);
        if let Some(ref fs) = overlay_parent.fs() {
            overlay_node.set_overlay_fs(Arc::clone(fs));
        }
        if let Some(label) = label {
            label.initialize(overlay_node.as_ref()).map_err(|reason| {
                FileSystemError::new(FileSystemErrorKind::PermissionDenied, reason)
            })?;
        }
        Ok(overlay_node)
    }

    fn create_hardlink(
        &self,
        link_parent: &Arc<dyn VfsNode>,
        link_name: &String,
        target_node: &Arc<dyn VfsNode>,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        let _change = crate::fs::vfs_v2::manager::NamespaceChange;
        let _namespace = self.lock_namespace()?;
        let _forget = ForgetStacks::new(self).child(link_parent, link_name);
        let upper = self.get_upper_layer()?;
        let upper_fs = Self::fs_from_mount(&upper.0)?;
        let overlay_parent = overlay_node(link_parent)?;
        // The node's own fields: its methods take the namespace lock held here.
        let overlay_target = overlay_node(target_node)?;
        let target_path = overlay_target.path.clone();
        let parent_path = overlay_parent.path.clone();
        self.check_directory(overlay_parent)?;
        if link_name.starts_with(WHITEOUT_PREFIX) {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidPath,
                "Overlay names cannot start with .wh.",
            ));
        }
        if overlay_target.file_type == FileType::Directory {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidOperation,
                "Directories cannot be hard linked",
            ));
        }
        let link_path = if parent_path == "/" {
            format!("/{link_name}")
        } else {
            format!("{parent_path}/{link_name}")
        };
        // As with creation, the name must be free in the merged namespace.
        match self.stack(&link_path) {
            Ok(_) => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::AlreadyExists,
                    "Entry already exists in overlay",
                ));
            }
            Err(error)
                if matches!(
                    error.kind,
                    FileSystemErrorKind::NotFound | FileSystemErrorKind::NotADirectory
                ) => {}
            Err(error) => return Err(error),
        }
        // Both names must refer to the one upper inode: a link to a lower
        // file links its copy, which every later write goes to.
        if !self.is_upper(&self.visible(&target_path)?) {
            self.copy_up(&target_path)?;
        }
        if !self.is_upper(&self.visible(&parent_path)?) {
            self.copy_up(&parent_path)?;
        }
        let upper_target = self.resolve_in_layer(&upper.0, &upper.1, &target_path)?;
        let upper_parent = self.resolve_in_layer(&upper.0, &upper.1, &parent_path)?;
        let whiteout = format!("{WHITEOUT_PREFIX}{link_name}");
        let whiteouted = match upper_fs.lookup(&upper_parent, &whiteout) {
            Ok(_) => true,
            Err(error) if error.kind == FileSystemErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        let new_node = upper_fs.create_hardlink(&upper_parent, link_name, &upper_target)?;
        if whiteouted {
            let _ = upper_fs.remove(&upper_parent, &whiteout);
        }
        let metadata = new_node.metadata()?;
        // One inode under two names: share its record (number and labels).
        let inode = overlay_target.inode.clone();
        self.inode_ids
            .write()
            .by_path
            .insert(link_path.clone(), inode.clone());
        let link = OverlayNode::new(link_name.clone(), link_path, metadata.file_type, inode);
        if let Some(ref fs) = overlay_parent.fs() {
            link.set_overlay_fs(Arc::clone(fs));
        }
        Ok(link)
    }

    fn remove(&self, parent_node: &Arc<dyn VfsNode>, name: &String) -> Result<(), FileSystemError> {
        let _change = crate::fs::vfs_v2::manager::NamespaceChange;
        let _namespace = self.lock_namespace()?;
        let _forget = ForgetStacks::new(self).child(parent_node, name);
        let overlay_parent = parent_node
            .as_any()
            .downcast_ref::<OverlayNode>()
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Invalid node type for OverlayFS",
                )
            })?;
        self.check_directory(overlay_parent)?;

        let child_path = if overlay_parent.path == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", overlay_parent.path, name)
        };

        let entry = self.visible(&child_path)?;
        if entry.node.file_type()? == FileType::Directory
            && !self.merged_entries(&child_path)?.is_empty()
        {
            return Err(FileSystemError::new(
                FileSystemErrorKind::DirectoryNotEmpty,
                "Overlay directory is not empty",
            ));
        }
        if self.is_upper(&entry) {
            let (upper_mount, upper_root) = self.get_upper_layer()?;
            let upper_fs = Self::fs_from_mount(&upper_mount)?;
            let upper_parent =
                self.resolve_in_layer(&upper_mount, &upper_root, &overlay_parent.path)?;
            // An empty-looking upper directory can still hold whiteouts and
            // an opaque marker.
            if entry.node.file_type()? == FileType::Directory {
                for marker in upper_fs.readdir(&entry.node)? {
                    if marker.name.starts_with(WHITEOUT_PREFIX) {
                        upper_fs.remove(&entry.node, &marker.name)?;
                    }
                }
            }
            upper_fs.remove(&upper_parent, name)?;
        }
        // Hide whatever a lower layer still shows of the name.
        match self.stack(&child_path) {
            Ok(_) => self.create_whiteout(&child_path)?,
            Err(error) if error.kind == FileSystemErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        self.inode_ids.write().by_path.remove(&child_path);
        Ok(())
    }

    fn rename(
        &self,
        old_parent: &Arc<dyn VfsNode>,
        old_name: &String,
        new_parent: &Arc<dyn VfsNode>,
        new_name: &String,
    ) -> Result<(), FileSystemError> {
        let _change = crate::fs::vfs_v2::manager::NamespaceChange;
        self.rename_upper_regular(
            old_parent,
            old_name,
            new_parent,
            new_name,
            |fs, parent, old, new| fs.rename(parent, old, parent, new),
        )
    }

    fn root_node(&self) -> Arc<dyn VfsNode> {
        Arc::clone(&self.root_node) as Arc<dyn VfsNode>
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn is_read_only(&self) -> bool {
        self.upper.is_none()
    }

    fn readdir(
        &self,
        node: &Arc<dyn VfsNode>,
    ) -> Result<Vec<DirectoryEntryInternal>, FileSystemError> {
        let _namespace = self.lock_namespace()?;
        let overlay_node = node.as_any().downcast_ref::<OverlayNode>().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Invalid node type for OverlayFS",
            )
        })?;
        self.check_directory(overlay_node)?;

        let mut entries = Vec::new();

        // Get parent directory file_id for ".."
        let parent_path = overlay_node
            .path
            .rsplit_once('/')
            .map(|(p, _)| p)
            .filter(|p| !p.is_empty())
            .unwrap_or("/");
        let parent_file_id = self.inode_for_path(parent_path);

        // Add "." and ".." entries
        entries.push(DirectoryEntryInternal {
            name: ".".to_string(),
            file_type: FileType::Directory,
            file_id: overlay_node.inode.id,
        });
        entries.push(DirectoryEntryInternal {
            name: "..".to_string(),
            file_type: FileType::Directory,
            file_id: parent_file_id,
        });

        for (name, file_type) in self.merged_entries(&overlay_node.path)? {
            entries.push(DirectoryEntryInternal {
                name,
                file_type,
                file_id: 0,
            });
        }
        for entry in &mut entries {
            if entry.name != "." && entry.name != ".." {
                entry.file_id = self.child_inode(&overlay_node.path, &entry.name);
            }
        }
        entries.sort_by(|a, b| a.file_id.cmp(&b.file_id)); // Sort entries by file_id
        Ok(entries)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// File object for OverlayFS directory operations
///
/// OverlayDirectoryObject handles reading directory entries from overlayfs,
/// merging entries from upper and lower layers while respecting whiteout files.
pub struct OverlayDirectoryObject {
    overlay_fs: Arc<OverlayFS>,
    path: String, // Store path instead of node
    position: IrqRwSpinLock<u64>,
    /// The merged listing, taken by the first read from the start, as Linux
    /// overlayfs caches it per open directory. Positions index this
    /// snapshot, so removing entries while reading (as `rm -rf` does) skips
    /// none of the rest.
    entries: IrqRwSpinLock<Option<Arc<Vec<crate::fs::DirectoryEntryInternal>>>>,
}

impl OverlayDirectoryObject {
    pub fn new(overlay_fs: Arc<OverlayFS>, path: String) -> Self {
        Self {
            overlay_fs,
            path,
            position: IrqRwSpinLock::new(0),
            entries: IrqRwSpinLock::new(None),
        }
    }

    /// Collect all directory entries from all layers, handling whiteouts and merging
    fn collect_directory_entries(
        &self,
    ) -> Result<Vec<crate::fs::DirectoryEntryInternal>, FileSystemError> {
        let mut special_entries = Vec::new();

        // The caller holds the namespace lock; do not recursively call lookup.
        let current_file_id = self.overlay_fs.get_metadata_for_path(&self.path)?.file_id;
        let parent_path = self
            .path
            .rsplit_once('/')
            .map(|(p, _)| p)
            .filter(|p| !p.is_empty())
            .unwrap_or("/");
        let parent_file_id = self.overlay_fs.inode_for_path(parent_path);

        // Add "." and ".." entries first
        special_entries.push(crate::fs::DirectoryEntryInternal {
            name: ".".to_string(),
            file_type: FileType::Directory,
            file_id: current_file_id,
            size: 0,
            metadata: None,
        });
        special_entries.push(crate::fs::DirectoryEntryInternal {
            name: "..".to_string(),
            file_type: FileType::Directory,
            file_id: parent_file_id,
            size: 0,
            metadata: None,
        });

        let mut all_entries: Vec<_> = self
            .overlay_fs
            .merged_entries(&self.path)?
            .into_iter()
            .map(|(name, file_type)| crate::fs::DirectoryEntryInternal {
                name,
                file_type,
                file_id: 0,
                size: 0,
                metadata: None,
            })
            .collect();
        for entry in &mut all_entries {
            entry.file_id = self.overlay_fs.child_inode(&self.path, &entry.name);
        }
        // Sort entries by file_id to maintain consistent order
        all_entries.sort_by(|a, b| a.file_id.cmp(&b.file_id));
        special_entries.extend(all_entries);
        Ok(special_entries)
    }
}

impl StreamOps for OverlayDirectoryObject {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        let _namespace = self
            .overlay_fs
            .lock_namespace()
            .map_err(StreamError::from)?;
        let position = *self.position.read() as usize;
        let cached = self.entries.read().clone();
        let all_entries = match cached {
            Some(entries) if position != 0 => entries,
            _ => {
                let entries = Arc::new(
                    self.collect_directory_entries()
                        .map_err(StreamError::from)?,
                );
                *self.entries.write() = Some(entries.clone());
                entries
            }
        };

        if position >= all_entries.len() {
            return Ok(0); // EOF
        }

        // Get current entry
        let fs_entry = &all_entries[position];

        // Convert to binary format
        let mut dir_entry = crate::fs::DirectoryEntry::from_internal(fs_entry);
        if fs_entry.name != "." && fs_entry.name != ".." {
            let path = format!("{}/{}", self.path.trim_end_matches('/'), fs_entry.name);
            // An entry removed since the listing was taken still reads, as on
            // Linux; it has no size any more.
            dir_entry.size = self
                .overlay_fs
                .get_metadata_for_path(&path)
                .map_or(0, |metadata| metadata.size as u64);
        }

        // Calculate actual entry size
        let entry_size = dir_entry.entry_size();

        // Check buffer size
        if buffer.len() < entry_size {
            return Err(StreamError::InvalidArgument); // Buffer too small
        }

        // Treat struct as byte array
        let entry_bytes =
            unsafe { core::slice::from_raw_parts(&dir_entry as *const _ as *const u8, entry_size) };

        // Copy to buffer
        buffer[..entry_size].copy_from_slice(entry_bytes);

        // Move to next entry
        *self.position.write() += 1;

        Ok(entry_size)
    }

    fn write(&self, _buffer: &[u8]) -> Result<usize, StreamError> {
        // Directories cannot be written to directly
        Err(StreamError::from(FileSystemError::new(
            FileSystemErrorKind::IsADirectory,
            "Cannot write to directory",
        )))
    }
}

impl ControlOps for OverlayDirectoryObject {
    // Overlay directories don't support control operations
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("Control operations not supported on overlay directories")
    }
}

impl MemoryMappingOps for OverlayDirectoryObject {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        Err("Memory mapping not supported for directories")
    }

    fn on_mapped(&self, _vaddr: usize, _paddr: u64, _length: usize, _offset: usize) {
        // Directories don't support memory mapping
    }

    fn on_unmapped(&self, _vaddr: usize, _length: usize) {
        // Directories don't support memory mapping
    }

    fn supports_mmap(&self) -> bool {
        false
    }
}

impl FileObject for OverlayDirectoryObject {
    fn seek(&self, whence: crate::fs::SeekFrom) -> Result<u64, StreamError> {
        // Back to the start (rewinddir), which takes a new listing, or to a
        // position an earlier read reported.
        match whence {
            crate::fs::SeekFrom::Start(position) => {
                *self.position.write() = position;
                Ok(position)
            }
            crate::fs::SeekFrom::Current(0) => Ok(*self.position.read()),
            _ => Err(StreamError::NotSupported),
        }
    }

    fn metadata(&self) -> Result<crate::fs::FileMetadata, StreamError> {
        let _namespace = self
            .overlay_fs
            .lock_namespace()
            .map_err(StreamError::from)?;
        // Get metadata for the directory path
        self.overlay_fs
            .get_metadata_for_path(&self.path)
            .map_err(StreamError::from)
    }

    fn truncate(&self, _size: u64) -> Result<(), StreamError> {
        Err(StreamError::from(FileSystemError::new(
            FileSystemErrorKind::IsADirectory,
            "Cannot truncate directory",
        )))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl crate::object::capability::selectable::Selectable for OverlayDirectoryObject {
    fn wait_until_ready(
        &self,
        _interest: crate::object::capability::selectable::ReadyInterest,
        _trapframe: &mut crate::arch::Trapframe,
        _timeout_ticks: Option<u64>,
        _min_wait_ticks: u64,
    ) -> crate::object::capability::selectable::SelectWaitOutcome {
        crate::object::capability::selectable::SelectWaitOutcome::Ready
    }
}

/// Driver for creating OverlayFS instances
///
/// This driver implements the FileSystemDriver trait to allow OverlayFS
/// to be created through the standard filesystem driver infrastructure.
/// Currently, OverlayFS instances are typically created programmatically
/// rather than through driver parameters due to the complexity of specifying
/// multiple layer mount points.
pub struct OverlayFSDriver;

impl FileSystemDriver for OverlayFSDriver {
    fn create_from_memory(
        &self,
        _memory_area: &MemoryArea,
    ) -> Result<Arc<dyn FileSystemOperations>, FileSystemError> {
        Ok(OverlayFS::create_from_option_string(None, None, Vec::new()))
    }

    fn create_from_params(
        &self,
        _params: &dyn crate::fs::params::FileSystemParams,
    ) -> Result<Arc<dyn FileSystemOperations>, FileSystemError> {
        Ok(OverlayFS::create_from_option_string(None, None, Vec::new()))
    }

    fn name(&self) -> &'static str {
        "overlayfs"
    }

    fn filesystem_type(&self) -> crate::fs::FileSystemType {
        crate::fs::FileSystemType::Virtual
    }
}

/// Register the OverlayFS driver with the filesystem driver manager
///
/// This function is called during kernel initialization to make the OverlayFS
/// driver available for use. It's automatically invoked by the driver_initcall
/// mechanism.
fn register_driver() {
    let fs_driver_manager = get_fs_driver_manager();
    fs_driver_manager.register_driver(Box::new(OverlayFSDriver));
}

driver_initcall!(register_driver);

// ========================================================================
// Implementation Notes and Usage Examples
// ========================================================================
//
// ## Creating an Overlay
//
// ```rust,no_run
// // Mount base filesystem
// let base_fs = create_base_filesystem()?;
// vfs.mount(base_fs, "/base", 0)?;
//
// // Mount overlay filesystem
// let overlay_fs = create_overlay_filesystem()?;
// vfs.mount(overlay_fs, "/overlay", 0)?;
//
// // Create overlay combining them
// let (base_mount, base_entry) = vfs.resolve_path("/base")?;
// let (overlay_mount, overlay_entry) = vfs.resolve_path("/overlay")?;
//
// let overlay = OverlayFS::new(
//     Some((overlay_mount, overlay_entry)),  // Upper (writable)
//     vec![(base_mount, base_entry)],        // Lower (read-only)
//     "system_overlay".to_string()
// )?;
//
// vfs.mount(overlay, "/merged", 0)?;
// ```
//
// ## Key Behaviors
//
// - **Read operations**: Check upper first, then lower layers in order
// - **Write operations**: Always go to upper layer (copy-up if needed)
// - **Delete operations**: Create whiteout files in upper layer
// - **Directory listing**: Merge all layers, respecting whiteouts
//
// ## Whiteout Files
//
// To hide `/merged/file.txt`, create `/overlay/.wh.file.txt` in upper layer.
// A whiteout in a lower layer hides the name in the layers below it, and a
// directory holding `.wh..wh..opq` hides the same directory below it: the
// conventions OCI image layers use.
//

// ========================================================================
// Usage Examples - Normal Filesystem Approach
// ========================================================================
//
// ## Example 1: Basic Overlay (Same VFS)
//
// ```rust,no_run
// // Setup base filesystem
// let base_fs = crate::fs::vfs_v2::drivers::tmpfs::TmpFS::new(0);
// vfs.mount(base_fs, "/base", 0)?;
//
// // Setup upper filesystem for writes
// let upper_fs = crate::fs::vfs_v2::drivers::tmpfs::TmpFS::new(0);
// vfs.mount(upper_fs, "/upper", 0)?;
//
// // Create overlay combining them - NORMAL FILESYSTEM APPROACH
// let overlay = OverlayFS::new_from_paths(
//     &vfs,
//     Some("/upper"),           // Upper layer (writable)
//     vec!["/base"],           // Lower layers (read-only)
//     "my_overlay"
// )?;
//
// // Mount like any other filesystem!
// vfs.mount(overlay, "/merged", 0)?;
// ```
//
// ## Example 2: Multi-layer Overlay
//
// ```rust,no_run
// // Mount multiple base layers
// vfs.mount(system_fs, "/system", 0)?;    // System files
// vfs.mount(config_fs, "/config", 0)?;    // Configuration
// vfs.mount(overlay_fs, "/overlay", 0)?;  // Overlay workspace
//
// // Create multi-layer overlay
// let overlay = OverlayFS::new_from_paths(
//     &vfs,
//     Some("/overlay"),         // Writable layer
//     vec!["/config", "/system"], // Read-only layers (priority order)
//     "container_overlay"
// )?;
//
// // Mount normally
// vfs.mount(overlay, "/merged", 0)?;
// ```
//
// ## Benefits of Normal Filesystem Approach
//
// - **Consistent API**: Uses standard mount()/unmount() operations
// - **No special VFS methods**: No need for create_and_mount_overlay() etc.
// - **Flexible**: Can be combined with other filesystem operations
// - **Maintainable**: Less complexity in VfsManager
// - **Testable**: Easy to unit test overlay creation independently
//

// ========================================================================
// Usage Examples - Including Cross-VFS Support
// ========================================================================
//
// ## Example 1: Same-VFS Overlay
//
// ```rust,no_run
// // Setup base filesystem
// let base_fs = crate::fs::vfs_v2::drivers::tmpfs::TmpFS::new(0);
// vfs.mount(base_fs, "/base", 0)?;
//
// // Setup upper filesystem for writes
// let upper_fs = crate::fs::vfs_v2::drivers::tmpfs::TmpFS::new(0);
// vfs.mount(upper_fs, "/upper", 0)?;
//
// // Create overlay combining them - NORMAL FILESYSTEM APPROACH
// let overlay = OverlayFS::new_from_paths(
//     &vfs,
//     Some("/upper"),           // Upper layer (writable)
//     vec!["/base"],           // Lower layers (read-only)
//     "my_overlay"
// )?;
//
// // Mount like any other filesystem!
// vfs.mount(overlay, "/merged", 0)?;
// ```
//
// ## Example 2: Cross-VFS Overlay (Container Scenario)
//
// ```rust,no_run
// // Get global VFS with base system
// let base_vfs = get_global_vfs_manager();
//
// // Create container VFS
// let container_vfs = VfsManager::new();
//
// // Mount container-specific filesystems
// let overlay_fs = TmpFS::new(0);
// container_vfs.mount(overlay_fs, "/overlay", 0)?;
//
// let config_fs = TmpFS::new(0);
// container_vfs.mount(config_fs, "/config", 0)?;
//
// // Create cross-VFS overlay: base system from global VFS, overlay from container VFS
// let overlay = OverlayFS::new_from_paths_and_vfs(
//     Some((&container_vfs, "/overlay")),       // Upper in container VFS (writable)
//     vec![
//         (&container_vfs, "/config"),           // Container config (higher priority)
//         (&base_vfs, "/system"),               // Global system files (lower priority)
//     ],
//     "container_overlay"
// )?;
//
// // Mount in container VFS - completely seamless!
// container_vfs.mount(overlay, "/", 0)?;
// ```
//
// ## Example 3: Multi-layer Same-VFS Overlay
//
// ```rust,no_run
// // Mount multiple base layers
// vfs.mount(system_fs, "/system", 0)?;    // System files
// vfs.mount(config_fs, "/config", 0)?;    // Configuration
// vfs.mount(overlay_fs, "/overlay", 0)?;  // Overlay workspace
//
// // Create multi-layer overlay
// let overlay = OverlayFS::new_from_paths(
//     &vfs,
//     Some("/overlay"),         // Writable layer
//     vec!["/config", "/system"], // Read-only layers (priority order)
//     "container_overlay"
// )?;
//
// // Mount normally
// vfs.mount(overlay, "/merged", 0)?;
// ```
//
// ## Benefits of This Approach
//
// - **Cross-VFS Support**: Layers can come from different VFS managers
// - **Consistent API**: Uses standard mount()/unmount() operations
// - **No special VFS methods**: No need for create_and_mount_overlay() etc.
// - **Flexible**: Can be combined with other filesystem operations
// - **Container-friendly**: Perfect for namespace isolation
// - **Maintainable**: Less complexity in VfsManager
// - **Testable**: Easy to unit test overlay creation independently
//

#[cfg(test)]
mod tests;
