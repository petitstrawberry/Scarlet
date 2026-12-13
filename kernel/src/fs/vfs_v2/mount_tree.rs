//! VFS v2 Mount Tree Implementation
//!
//! This module provides a new mount tree architecture for VFS v2 that supports:
//! - Hierarchical mount points with parent-child relationships
//! - Bind mounts and overlay mounts
//! - Proper path resolution across mount boundaries
//! - Efficient mount point lookup and traversal

use crate::sync::IrqRwSpinLock;
use crate::sync::sequence::IdSequence;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use super::core::{FileSystemOperations, VfsEntry};
use super::manager::{PathResolutionOptions, VfsManager};
use crate::fs::{FileSystemError, FileSystemErrorKind};

pub type VfsResult<T> = Result<T, FileSystemError>;
pub type VfsEntryRef = Arc<VfsEntry>;
pub type VfsEntryWeakRef = Weak<VfsEntry>;

// Helper function to create FileSystemError
fn vfs_error(kind: FileSystemErrorKind, message: &str) -> FileSystemError {
    FileSystemError::new(kind, message)
}

/// Unique identifier for mount points
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MountId(u64);

impl MountId {
    /// Allocate a non-reused identity; panics if the 64-bit space is exhausted.
    pub(crate) fn new() -> Self {
        static IDS: IdSequence = IdSequence::new();
        Self(IDS.reserve().expect("MountId identities exhausted").get())
    }
}

/// Unique identifier for VfsManager instances
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VfsManagerId(u64);

impl VfsManagerId {
    /// Allocate a non-reused identity; panics if the 64-bit space is exhausted.
    pub fn new() -> Self {
        static IDS: IdSequence = IdSequence::new();
        Self(
            IDS.reserve()
                .expect("VfsManagerId identities exhausted")
                .get(),
        )
    }
}

/// Type of mount operation
#[derive(Debug, Clone)]
pub enum MountType {
    /// Regular mount
    Regular,
    /// Bind mount (mount existing directory at another location)
    Bind,
    /// Overlay mount (overlay multiple directories)
    Overlay {
        /// The list of overlay layers (top to bottom priority)
        layers: Vec<VfsEntryRef>,
    },
}

/// Mount options (for compatibility with manager_v2.rs)
#[derive(Debug, Clone, Default)]
pub struct MountOptionsV2 {
    pub readonly: bool,
    pub flags: u32,
}

/// Immutable, per-mount restrictions. Unknown bits are rejected before publication.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MountRestrictions(u32);
impl MountRestrictions {
    /// Nothing reached through the mount may be changed: no file data,
    /// names, attributes or extended attributes. Device, FIFO and socket
    /// nodes keep working; they are not stored in the mounted filesystem.
    pub const READ_ONLY: u32 = 1;
    pub const NO_PRIVILEGE_GAIN: u32 = 2;
    pub const NO_DEVICES: u32 = 4;
    pub const NO_EXECUTE: u32 = 8;
    pub fn from_bits(bits: u32) -> VfsResult<Self> {
        if bits & !(Self::READ_ONLY | Self::NO_PRIVILEGE_GAIN | Self::NO_DEVICES | Self::NO_EXECUTE)
            != 0
        {
            return Err(vfs_error(
                FileSystemErrorKind::NotSupported,
                "Unsupported mount restrictions",
            ));
        }
        Ok(Self(bits))
    }
    pub fn bits(self) -> u32 {
        self.0
    }
    /// These restrictions and `other`'s. Restrictions only ever accumulate.
    pub fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    pub fn allows_writes(self) -> bool {
        self.0 & Self::READ_ONLY == 0
    }
    pub fn allows_execution(self) -> bool {
        self.0 & Self::NO_EXECUTE == 0
    }
    pub fn allows_devices(self) -> bool {
        self.0 & Self::NO_DEVICES == 0
    }
    pub fn allows_privilege_gain(self) -> bool {
        self.0 & Self::NO_PRIVILEGE_GAIN == 0
    }
}

/// Mount point information
#[derive(Debug)]
pub struct MountPoint {
    /// Unique mount ID
    pub id: MountId,
    pub restrictions: MountRestrictions,
    /// Type of mount
    pub mount_type: MountType,
    /// Mount path (relative to parent mount)
    pub path: IrqRwSpinLock<String>,
    /// Root entry of the mounted filesystem
    pub root: VfsEntryRef,
    /// Strong reference to the mounted filesystem (Regular mounts only)
    pub filesystem: Option<Arc<dyn FileSystemOperations>>,
    /// Parent mount (weak reference to avoid cycles)
    pub parent: IrqRwSpinLock<Option<Weak<MountPoint>>>,
    /// Parent entry (strong reference to the VFS entry at the mount point to ensure it stays alive)
    pub parent_entry: IrqRwSpinLock<Option<VfsEntryRef>>,
    /// Child mounts: shared map of VfsEntry ID to MountPoint
    pub children: Arc<IrqRwSpinLock<BTreeMap<u64, Arc<MountPoint>>>>,
}

impl MountPoint {
    /// Fail with `ReadOnly` if the mount forbids changes.
    pub fn check_writable(&self) -> VfsResult<()> {
        if self.restrictions.allows_writes() {
            Ok(())
        } else {
            Err(vfs_error(FileSystemErrorKind::ReadOnly, "Read-only mount"))
        }
    }

    /// Create a new regular mount point
    pub fn new_regular(
        path: String,
        root: VfsEntryRef,
        filesystem: Arc<dyn FileSystemOperations>,
    ) -> Arc<Self> {
        Self::new_regular_restricted(path, root, filesystem, MountRestrictions::default())
    }

    pub fn new_regular_restricted(
        path: String,
        root: VfsEntryRef,
        filesystem: Arc<dyn FileSystemOperations>,
        restrictions: MountRestrictions,
    ) -> Arc<Self> {
        Arc::new(Self {
            id: MountId::new(),
            restrictions,
            mount_type: MountType::Regular,
            path: IrqRwSpinLock::new(path),
            root,
            filesystem: Some(filesystem),
            parent: IrqRwSpinLock::new(None),
            parent_entry: IrqRwSpinLock::new(None),
            children: Arc::new(IrqRwSpinLock::new(BTreeMap::new())),
        })
    }

    /// Create a new bind mount point
    pub fn new_bind(
        path: String,
        source: VfsEntryRef,
        restrictions: MountRestrictions,
    ) -> Arc<Self> {
        let filesystem = source.node().filesystem().and_then(|fs| fs.upgrade());
        Arc::new(Self {
            id: MountId::new(),
            restrictions,
            mount_type: MountType::Bind,
            path: IrqRwSpinLock::new(path),
            root: source,
            filesystem,
            parent: IrqRwSpinLock::new(None),
            parent_entry: IrqRwSpinLock::new(None),
            children: Arc::new(IrqRwSpinLock::new(BTreeMap::new())),
        })
    }

    /// Create a new overlay mount point
    pub fn new_overlay(path: String, layers: Vec<VfsEntryRef>) -> VfsResult<Arc<Self>> {
        if layers.is_empty() {
            return Err(vfs_error(
                FileSystemErrorKind::InvalidPath,
                "Overlay mount requires at least one layer",
            ));
        }

        // Use the top layer as the root
        let root = layers[0].clone();

        Ok(Arc::new(Self {
            id: MountId::new(),
            restrictions: MountRestrictions::default(),
            mount_type: MountType::Overlay {
                layers: layers.clone(),
            },
            path: IrqRwSpinLock::new(path),
            root,
            filesystem: None,
            parent: IrqRwSpinLock::new(None),
            parent_entry: IrqRwSpinLock::new(None),
            children: Arc::new(IrqRwSpinLock::new(BTreeMap::new())),
        }))
    }

    /// Get the parent mount point
    pub fn get_parent(&self) -> Option<Arc<MountPoint>> {
        self.parent.read().as_ref().and_then(|weak| weak.upgrade())
    }

    /// Check if this is the root mount
    pub fn is_root_mount(&self) -> bool {
        self.parent.read().is_none()
    }

    /// Get child mount by VfsEntry
    pub fn get_child(&self, entry: &VfsEntryRef) -> Option<Arc<MountPoint>> {
        let key = entry.node().id();
        self.children.read().get(&key).cloned()
    }

    /// Add a child mount by VfsEntry
    pub fn add_child(
        self: &Arc<Self>,
        entry: &VfsEntryRef,
        child: Arc<MountPoint>,
    ) -> VfsResult<()> {
        *child.parent.write() = Some(Arc::downgrade(self));
        *child.parent_entry.write() = Some(entry.clone());
        let key = entry.node().id();
        self.children.write().insert(key, child);
        crate::fs::vfs_v2::manager::namespace_changed();
        Ok(())
    }

    /// Remove a child mount by VfsEntry
    pub fn remove_child(&self, entry: &VfsEntryRef) -> Option<Arc<MountPoint>> {
        let key = entry.node().id();
        let removed = self.children.write().remove(&key);
        crate::fs::vfs_v2::manager::namespace_changed();
        removed
    }

    /// List all child mount IDs
    pub fn list_children(&self) -> Vec<u64> {
        self.children.read().keys().cloned().collect()
    }

    /// Check if this mount point is a bind mount
    pub fn is_bind_mount(&self) -> bool {
        matches!(self.mount_type, MountType::Bind { .. })
    }

    /// Get the bind source entry (for regular bind mounts only)
    pub fn get_bind_source(&self) -> Option<VfsEntryRef> {
        match &self.mount_type {
            MountType::Bind { .. } => Some(self.root.clone()),
            _ => None,
        }
    }

    /// Get cross-VFS bind information
    pub fn get_cross_vfs_info(&self) -> Option<(Weak<VfsManager>, &str, u64)> {
        match &self.mount_type {
            MountType::Bind { .. } => None,
            _ => None,
        }
    }
}

/// Mount tree manager for VFS v2
#[derive(Debug)]
pub struct MountTree {
    /// Root mount point (can be updated when mounting at "/")
    pub root_mount: IrqRwSpinLock<Arc<MountPoint>>,
}

impl MountTree {
    /// Create a new mount tree with the given root
    pub fn new(root_entry: VfsEntryRef, root_fs: Arc<dyn FileSystemOperations>) -> Self {
        let root_mount = MountPoint::new_regular("/".to_string(), root_entry, root_fs);
        let root_id = root_mount.id;

        let mut mounts = BTreeMap::new();
        mounts.insert(root_id, Arc::downgrade(&root_mount));

        Self {
            root_mount: IrqRwSpinLock::new(root_mount.clone()),
        }
    }

    /// Create a bind mount.
    ///
    /// # Arguments
    /// * `source_entry` - The VFS entry to be mounted.
    /// * `target_entry` - The VFS entry where the source will be mounted.
    /// * `target_mount_point` - The mount point containing the target entry.
    pub fn bind_mount(
        &self,
        source_entry: VfsEntryRef,
        source_mount: Arc<MountPoint>,
        target_entry: VfsEntryRef,
        target_mount_point: Arc<MountPoint>,
    ) -> VfsResult<MountId> {
        // Create a new bind mount point. The name of the mount point is the name of the target entry.
        let bind_mount =
            MountPoint::new_bind(target_entry.name(), source_entry, source_mount.restrictions);
        let mount_id = bind_mount.id;

        // Add the new mount as a child of the target's containing mount point, attached to the target entry.
        target_mount_point.add_child(&target_entry, bind_mount.clone())?;

        Ok(mount_id)
    }

    /// Mount a filesystem at a specific entry in the mount tree.
    pub fn mount(
        &self,
        target_entry: VfsEntryRef,
        target_mount_point: Arc<MountPoint>,
        filesystem: Arc<dyn FileSystemOperations>,
        restrictions: MountRestrictions,
    ) -> VfsResult<MountId> {
        // The root of the new filesystem.
        let new_fs_root_node = filesystem.root_node();

        // Create a VfsEntry for the root of the new filesystem.
        let new_fs_root_entry = VfsEntry::new(None, "/".to_string(), new_fs_root_node);

        // Create a new mount point for the filesystem.
        let new_mount = MountPoint::new_regular_restricted(
            target_entry.name(),
            new_fs_root_entry,
            filesystem.clone(),
            restrictions,
        );
        let mount_id = new_mount.id;

        // Add the new mount as a child to the target's mount point.
        target_mount_point.add_child(&target_entry, new_mount.clone())?;

        Ok(mount_id)
    }

    /// Replaces the root mount point.
    pub fn replace_root(&self, new_root: Arc<MountPoint>) {
        *self.root_mount.write() = new_root.clone();
    }

    /// Check if a path is a mount point
    ///
    /// # Arguments
    /// * `entry_to_check` - The VFS entry to check if it is a mount point.
    /// * `mount_point_to_check` - The mount point to check against.
    ///
    /// # Notes
    /// `entry_to_check` and `mount_point_to_check` should be in the same mount point.
    pub fn is_mount_point(
        &self,
        entry_to_check: &VfsEntryRef,
        mount_point_to_check: &Arc<MountPoint>,
    ) -> bool {
        // let node_to_check = entry_to_check.node();
        // let node_id = node_to_check.id();

        // let fs_ptr_to_check = match node_to_check.filesystem().and_then(|w| w.upgrade()) {
        //     Some(fs) => Arc::as_ptr(&fs) as *const (),
        //     None => return false,
        // };

        // for mount in self.mounts.read().values().filter_map(|w| w.upgrade()) {
        //     if let Some(parent_entry) = &mount.parent_entry {
        //         if parent_entry.node().id() == node_id {
        //             let parent_fs_ptr = parent_entry.node().filesystem().and_then(|w| w.upgrade())
        //                 .map(|fs| Arc::as_ptr(&fs) as *const ());
        //             if parent_fs_ptr == Some(fs_ptr_to_check) {
        //                 return true;
        //             }
        //         }
        //     }
        //

        let children = mount_point_to_check.children.read();
        children.contains_key(&entry_to_check.node().id())
    }

    /// Check if an entry is a source for a bind mount
    pub fn is_bind_source(&self, entry_to_check: &VfsEntryRef) -> bool {
        let node = entry_to_check.node();
        let Some(filesystem) = node.filesystem().and_then(|weak| weak.upgrade()) else {
            return false;
        };
        self.is_bind_source_in_mount(&self.root_mount.read(), filesystem.fs_id(), node.id())
    }

    fn is_bind_source_in_mount(
        &self,
        mount: &Arc<MountPoint>,
        filesystem: crate::fs::vfs_v2::core::FileSystemId,
        node_id: u64,
    ) -> bool {
        let root = mount.root.node();
        if mount.is_bind_mount()
            && root.id() == node_id
            && root
                .filesystem()
                .and_then(|weak| weak.upgrade())
                .is_some_and(|fs| fs.fs_id() == filesystem)
        {
            return true;
        }
        mount
            .children
            .read()
            .values()
            .any(|child| self.is_bind_source_in_mount(child, filesystem, node_id))
    }

    /// Check if an entry is used in a mount (either as a mount point or a bind source)
    pub fn is_entry_used_in_mount(
        &self,
        entry_to_check: &VfsEntryRef,
        mount_point_to_check: &Arc<MountPoint>,
    ) -> bool {
        self.is_mount_point(entry_to_check, mount_point_to_check)
            || self.is_bind_source(entry_to_check)
    }

    /// Unmount a filesystem
    pub fn unmount(
        &self,
        entry: &VfsEntryRef,
        parent_mount_point: &Arc<MountPoint>,
    ) -> VfsResult<Arc<MountPoint>> {
        let removed_mount = parent_mount_point.remove_child(&entry);
        match removed_mount {
            Some(mount) => Ok(mount),
            None => Err(vfs_error(
                FileSystemErrorKind::NotFound,
                "Mount point not found for unmount",
            )),
        }
    }

    /// Resolve a path to a VFS entry (automatically handles absolute/relative)
    pub fn resolve_path(&self, path: &str) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        self.resolve_path_from(None, None, path)
    }

    /// Resolve a path with specified options
    pub fn resolve_path_with_options(
        &self,
        path: &str,
        options: &PathResolutionOptions,
    ) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        self.resolve_path_from_with_options(None, None, path, options)
    }

    // /// Resolve a path from a base entry and mount point
    pub fn resolve_path_from(
        &self,
        base_entry: Option<&VfsEntryRef>,
        base_mount: Option<&Arc<MountPoint>>,
        path: &str,
    ) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        self.resolve_path_from_with_options(
            base_entry,
            base_mount,
            path,
            &PathResolutionOptions::default(),
        )
    }

    /// Unified path resolution from an optional base directory with options
    pub fn resolve_path_from_with_options(
        &self,
        base_entry: Option<&VfsEntryRef>,
        base_mount: Option<&Arc<MountPoint>>,
        path: &str,
        options: &PathResolutionOptions,
    ) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        if path.starts_with('/') {
            // Absolute path - ignore base and resolve from root
            self.resolve_path_internal(path, false, options)
        } else if let (Some(entry), Some(mount)) = (base_entry, base_mount) {
            // Relative path with explicit base
            self.resolve_path_from_internal(entry, mount, path, false, options)
        } else {
            Err(vfs_error(
                FileSystemErrorKind::InvalidPath,
                "Relative path resolution requires base entry and mount",
            ))
        }
    }

    /// Resolve a path to the mount point entry (not the mounted content)
    /// This is used for unmount operations where we need the actual mount point
    pub fn resolve_mount_point(&self, path: &str) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        // Use the same resolution logic but ensure we resolve to the mount point
        self.resolve_mount_point_with_options(path, &PathResolutionOptions::default())
    }

    /// Resolve a path to the mount point entry with options
    pub fn resolve_mount_point_with_options(
        &self,
        path: &str,
        options: &PathResolutionOptions,
    ) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        self.resolve_mount_point_from_with_options(None, None, path, options)
    }

    pub fn resolve_mount_point_from(
        &self,
        base_entry: &VfsEntryRef,
        base_mount: &Arc<MountPoint>,
        path: &str,
    ) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        self.resolve_mount_point_from_with_options(
            Some(base_entry),
            Some(base_mount),
            path,
            &PathResolutionOptions::default(),
        )
    }

    pub fn resolve_mount_point_from_with_options(
        &self,
        base_entry: Option<&VfsEntryRef>,
        base_mount: Option<&Arc<MountPoint>>,
        path: &str,
        options: &PathResolutionOptions,
    ) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        if path.starts_with('/') {
            // Absolute path - ignore base and resolve from root
            self.resolve_path_internal(path, true, options)
        } else if let (Some(entry), Some(mount)) = (base_entry, base_mount) {
            // Relative path with explicit base
            self.resolve_path_from_internal(entry, mount, path, true, options)
        } else {
            Err(vfs_error(
                FileSystemErrorKind::InvalidPath,
                "Relative path resolution requires base entry and mount",
            ))
        }
    }

    /// Mounts covering another mount root are children of that root. Keeping
    /// the covered mount in the tree preserves open descriptors, propagation
    /// channels, nested mounts and the exact topology to uncover on detach.
    fn follow_mounts(
        mut entry: VfsEntryRef,
        mut mount: Arc<MountPoint>,
        stop_before_last: bool,
    ) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        for _ in 0..256 {
            let Some(child) = mount.get_child(&entry) else {
                return Ok((entry, mount));
            };
            if stop_before_last && child.get_child(&child.root).is_none() {
                return Ok((entry, mount));
            }
            mount = child;
            entry = mount.root.clone();
        }
        Err(vfs_error(
            FileSystemErrorKind::InvalidPath,
            "Mount stack too deep",
        ))
    }

    fn resolve_path_internal(
        &self,
        path: &str,
        resolve_mount: bool,
        options: &PathResolutionOptions,
    ) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        // Check the path is a valid absolute path
        assert!(
            path.starts_with('/'),
            "resolve_path_internal: Path must be absolute, got '{}'",
            path
        );

        // Keep the mount alive without retaining the registry's IRQ-off lock:
        // resolving an uncached component can perform filesystem I/O.
        let root_mount = self.root_mount.read().clone();
        let root_entry = root_mount.root.clone();
        self.resolve_path_from_internal(&root_entry, &root_mount, path, resolve_mount, options)
    }

    fn resolve_path_from_internal(
        &self,
        base_entry: &VfsEntryRef,
        base_mount: &Arc<MountPoint>,
        path: &str,
        resolve_mount: bool,
        options: &PathResolutionOptions,
    ) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        self.resolve_path_from_internal_with_depth(
            base_entry,
            base_mount,
            path,
            resolve_mount,
            options,
            &mut 0,
        )
    }

    fn resolve_path_from_internal_with_depth(
        &self,
        base_entry: &VfsEntryRef,
        base_mount: &Arc<MountPoint>,
        path: &str,
        resolve_mount: bool,
        options: &PathResolutionOptions,
        symlinks_followed: &mut u32,
    ) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
        const MAX_SYMLINKS: u32 = 40;

        if path.is_empty() {
            return Err(vfs_error(FileSystemErrorKind::NotFound, "Empty pathname"));
        } else if path == "/" {
            // Special case for root path,
            let root_mount = self.root_mount.read().clone();
            return Ok((root_mount.root.clone(), root_mount));
        }

        // Keep `.`: file/. must fail, and link/. must follow the link even when
        // the caller requests not to follow the final component.
        let components: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let mut current_mount = base_mount.clone();
        let mut current_entry = base_entry.clone();

        for (i, component) in components.iter().enumerate() {
            let is_final_component = i == components.len() - 1;
            if !current_entry.node().is_directory()? {
                return Err(vfs_error(
                    FileSystemErrorKind::NotADirectory,
                    "Non-directory pathname component",
                ));
            }

            crate::shield::access::check(
                current_entry.node().as_ref(),
                crate::shield::access::EXECUTE,
            )?;
            if *component == ".." {
                // Handle parent directory traversal (same as original implementation)
                let is_at_mount_root = current_entry.node().id() == current_mount.root.node().id();

                if is_at_mount_root {
                    loop {
                        let parent_info = current_mount
                            .get_parent()
                            .zip(current_mount.parent_entry.read().clone());
                        let Some((parent_mount, parent_entry)) = parent_info else {
                            break;
                        };
                        let covered_root = Arc::ptr_eq(&parent_entry, &parent_mount.root);
                        current_mount = parent_mount;
                        current_entry = parent_entry;
                        if !covered_root {
                            break;
                        }
                    }
                    if !Arc::ptr_eq(&current_entry, &current_mount.root) {
                        current_entry = self.resolve_component(current_entry, "..")?;
                    }
                } else {
                    current_entry = self.resolve_component(current_entry, component)?;
                }
                (current_entry, current_mount) = Self::follow_mounts(
                    current_entry,
                    current_mount,
                    resolve_mount && is_final_component,
                )?;
            } else {
                // Regular path traversal with symlink handling based on options
                let should_follow_symlinks = if is_final_component {
                    // For the final component, check no_follow option
                    !options.no_follow || path.ends_with('/')
                } else {
                    // For intermediate components, always follow symlinks
                    true
                };

                if should_follow_symlinks {
                    let next_entry =
                        self.resolve_component_no_symlink(current_entry.clone(), &component)?;
                    if next_entry.node().is_symlink()? {
                        *symlinks_followed += 1;
                        if *symlinks_followed > MAX_SYMLINKS {
                            return Err(vfs_error(
                                FileSystemErrorKind::TooManySymlinks,
                                "Too many symbolic links",
                            ));
                        }
                        let link_target = next_entry
                            .node()
                            .read_link()
                            .map_err(|e| vfs_error(e.kind, &e.message))?;
                        let resolved = if link_target.starts_with('/') {
                            let (root_entry, root_mount) = {
                                let root_mount = self.root_mount.read().clone();
                                (root_mount.root.clone(), root_mount.clone())
                            };
                            self.resolve_path_from_internal_with_depth(
                                &root_entry,
                                &root_mount,
                                &link_target,
                                false,
                                &PathResolutionOptions { no_follow: false },
                                symlinks_followed,
                            )?
                        } else {
                            self.resolve_path_from_internal_with_depth(
                                &current_entry,
                                &current_mount,
                                &link_target,
                                false,
                                &PathResolutionOptions { no_follow: false },
                                symlinks_followed,
                            )?
                        };
                        current_entry = resolved.0;
                        current_mount = resolved.1;
                    } else {
                        current_entry = next_entry;
                    }
                } else {
                    // Don't follow symlinks - use direct filesystem lookup
                    current_entry = self.resolve_component_no_symlink(current_entry, &component)?;
                }

                (current_entry, current_mount) = Self::follow_mounts(
                    current_entry,
                    current_mount,
                    resolve_mount && is_final_component,
                )?;
            }
        }

        if path.ends_with('/') && !current_entry.node().is_directory()? {
            return Err(vfs_error(
                FileSystemErrorKind::NotADirectory,
                "Trailing slash requires a directory",
            ));
        }

        if path.ends_with('/') {
            crate::shield::access::check(
                current_entry.node().as_ref(),
                crate::shield::access::EXECUTE,
            )?;
        }
        Ok((current_entry, current_mount))
    }

    /// Resolve a single path component without following symlinks
    fn resolve_component_no_symlink(
        &self,
        entry: VfsEntryRef,
        component: &str,
    ) -> VfsResult<VfsEntryRef> {
        // Handle special cases
        if component == "." {
            return Ok(entry);
        }
        if component == ".." {
            return Ok(entry.parent().unwrap_or(entry));
        }

        // Check cache first (fast path)
        let component_string = component.to_string();
        if let Some(cached_child) = entry.get_child(&component_string) {
            return Ok(cached_child);
        }

        // Cache miss - perform filesystem lookup without symlink resolution
        let parent_node = entry.node();
        debug_assert!(
            parent_node.filesystem().is_some(),
            "resolve_component_no_symlink: parent_node.filesystem() is None"
        );
        let filesystem = parent_node
            .filesystem()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| {
                vfs_error(FileSystemErrorKind::NotSupported, "No filesystem reference")
            })?;

        // Ask filesystem to lookup the component
        let child_node = filesystem
            .lookup(&parent_node, &component_string)
            .map_err(|e| vfs_error(e.kind, &e.message))?;

        // Don't resolve symlinks - just create VfsEntry as-is
        let child_entry = VfsEntry::new(
            Some(Arc::downgrade(&entry)),
            component_string.clone(),
            child_node,
        );

        // Add to parent's cache
        entry.add_child(component_string, child_entry.clone());

        Ok(child_entry)
    }

    // Helper methods

    /// Parse a path into components
    pub fn parse_path(&self, path: &str) -> Vec<String> {
        path.split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .map(|s| s.to_string())
            .collect()
    }

    /// Get the full path of a mount point
    fn get_mount_path(&self, mount: &Arc<MountPoint>) -> String {
        let mut components = Vec::new();
        let mut current = mount.clone();
        while let Some(parent) = current.get_parent() {
            // A mount's name alone loses directories between mount points:
            // mounting at /work/build/tmp must retain /work/build as well.
            // Walk the actual mountpoint entry in its parent mount so renames
            // and nested/bind mounts preserve the caller's namespace path.
            let mut entry = current.parent_entry.read().clone();
            while let Some(node) = entry {
                if Arc::ptr_eq(&node, &parent.root) {
                    break;
                }
                let (name, parent_entry) = node.location();
                components.push(name);
                entry = parent_entry;
            }
            current = parent;
        }

        components.reverse();
        if components.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", components.join("/"))
        }
    }

    /// Get the full absolute path of a mount point
    ///
    /// This method constructs the complete absolute path for a given mount point
    /// by traversing the mount tree hierarchy.
    ///
    /// # Arguments
    /// * `mount` - The mount point to get the path for
    ///
    /// # Returns
    /// A `String` containing the absolute mount path
    pub fn get_mount_absolute_path(&self, mount: &Arc<MountPoint>) -> String {
        self.get_mount_path(mount)
    }

    /// Resolve a single path component within a VFS entry
    fn resolve_component(&self, entry: VfsEntryRef, component: &str) -> VfsResult<VfsEntryRef> {
        self.resolve_component_with_depth(entry, component, 0)
    }

    /// Resolve a single path component with symlink depth tracking
    fn resolve_component_with_depth(
        &self,
        entry: VfsEntryRef,
        component: &str,
        symlink_depth: u32,
    ) -> VfsResult<VfsEntryRef> {
        const MAX_SYMLINK_DEPTH: u32 = 32; // Prevent infinite symlink loops

        if symlink_depth > MAX_SYMLINK_DEPTH {
            return Err(vfs_error(
                FileSystemErrorKind::InvalidPath,
                "Too many symbolic links",
            ));
        }

        // Handle special cases
        if component == "." {
            return Ok(entry);
        }
        if component == ".." {
            return Ok(entry.parent().unwrap_or(entry));
        }

        // Check cache first (fast path)
        let component_string = component.to_string();
        if let Some(cached_child) = entry.get_child(&component_string) {
            // Check if cached entry is a symlink that needs resolution
            if cached_child.node().is_symlink()? {
                let link_target = cached_child
                    .node()
                    .read_link()
                    .map_err(|e| vfs_error(e.kind, &e.message))?;
                return self.resolve_symlink_target_with_depth(
                    &entry,
                    &link_target,
                    symlink_depth + 1,
                );
            }
            return Ok(cached_child);
        }

        // Cache miss - perform filesystem lookup
        let parent_node = entry.node();
        debug_assert!(
            parent_node.filesystem().is_some(),
            "resolve_component: parent_node.filesystem() is None"
        );
        let filesystem = parent_node
            .filesystem()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| {
                vfs_error(FileSystemErrorKind::NotSupported, "No filesystem reference")
            })?;
        // Ask filesystem to lookup the component
        let child_node = filesystem
            .lookup(&parent_node, &component_string)
            .map_err(|e| vfs_error(e.kind, &e.message))?;

        // Check if the resolved node is a symbolic link
        if child_node.is_symlink()? {
            // Resolve the symbolic link
            let link_target = child_node
                .read_link()
                .map_err(|e| vfs_error(e.kind, &e.message))?;

            // Recursively resolve the link target
            return self.resolve_symlink_target_with_depth(&entry, &link_target, symlink_depth + 1);
        }

        // Create new VfsEntry for the child
        let child_entry = VfsEntry::new(
            Some(Arc::downgrade(&entry)),
            component_string.clone(),
            child_node,
        );

        // Add to parent's cache
        entry.add_child(component_string, child_entry.clone());

        Ok(child_entry)
    }

    /// Resolve a symbolic link target
    fn resolve_symlink_target(
        &self,
        base_entry: &VfsEntryRef,
        target: &str,
    ) -> VfsResult<VfsEntryRef> {
        self.resolve_symlink_target_with_depth(base_entry, target, 0)
    }

    /// Resolve a symbolic link target with depth tracking
    fn resolve_symlink_target_with_depth(
        &self,
        base_entry: &VfsEntryRef,
        target: &str,
        symlink_depth: u32,
    ) -> VfsResult<VfsEntryRef> {
        const MAX_SYMLINK_DEPTH: u32 = 32; // Prevent infinite symlink loops

        if symlink_depth > MAX_SYMLINK_DEPTH {
            return Err(vfs_error(
                FileSystemErrorKind::InvalidPath,
                "Too many symbolic links",
            ));
        }

        if target.starts_with('/') {
            // Absolute path - resolve from root
            let (resolved_entry, _mount) = self.resolve_path_internal(
                target,
                false,
                &PathResolutionOptions { no_follow: false },
            )?;
            Ok(resolved_entry)
        } else {
            // Relative path - resolve from current directory
            let components = self.parse_path(target);
            let mut current_entry = base_entry.clone();

            for component in components {
                current_entry =
                    self.resolve_component_with_depth(current_entry, &component, symlink_depth)?;
            }

            Ok(current_entry)
        }
    }

    // /// Resolve cross-VFS path for bind mounts
    // fn resolve_cross_vfs_path(
    //     &self,
    //     mount_point: &MountPoint,
    //     relative_path: &str
    // ) -> VfsResult<(VfsEntryRef, Arc<MountPoint>)> {
    //     if let Some((source_vfs, source_path, _cache_timeout)) = mount_point.get_cross_vfs_info() {
    //         let source_vfs = source_vfs.upgrade()
    //             .ok_or_else(|| vfs_error(FileSystemErrorKind::NotFound, "Source VFS no longer available"))?;

    //         let full_source_path = if relative_path.is_empty() || relative_path == "/" {
    //             source_path.to_string()
    //         } else {
    //             format!("{}/{}", source_path.trim_end_matches('/'), relative_path.trim_start_matches('/'))
    //         };

    //         // Delegate to source VFS for complete resolution (including child mounts)
    //         source_vfs.resolve_path_cross_vfs(&full_source_path)
    //     } else {
    //         Err(vfs_error(FileSystemErrorKind::NotSupported, "Not a cross-VFS mount"))
    //     }
    // }
}
