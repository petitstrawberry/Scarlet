//! TmpFS v2 - Memory-based filesystem implementation
//!
//! This is a complete rewrite of TmpFS using the new VFS v2 architecture.
//! It implements FileSystemOperations directly and uses VfsNode for internal
//! structure representation.

use crate::shield::access::InodeAccess;

use crate::fs::vfs_v2::xattr::{self, Error as XattrError, SetMode};
use crate::sync::{IrqRwSpinLock, IrqSpinLock, Mutex};
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{any::Any, fmt::Debug};

use crate::device::manager::DeviceManager;
use crate::environment::PAGE_SIZE;
#[cfg(feature = "network")]
use crate::network::NetworkManager;
use crate::object::capability::{ControlOps, StreamError, StreamOps};
use crate::{
    device::{Device, DeviceType},
    driver_initcall,
    fs::{
        DeviceFileInfo, FileMetadata, FileObject, FilePermission, FileSystemDriver,
        FileSystemError, FileSystemErrorKind, FileType, SocketFileInfo, get_fs_driver_manager,
        vfs_v2::cache::PageCacheCapable,
    },
    mem::{page::ContiguousPages, page_cache::PageCacheManager},
    object::capability::MemoryMappingOps,
    vm::addr::phys_to_virt,
};

use super::super::core::{DirectoryEntryInternal, FileSystemId, FileSystemOperations, VfsNode};

/// TmpFS v2 - New memory-based filesystem implementation
///
/// This struct implements an in-memory filesystem for VFS v2.
/// It supports regular files, directories, and device nodes, with optional memory usage limits.
/// The internal structure is based on `TmpNode` and uses locking for thread safety.
///
pub struct TmpFS {
    /// Unique filesystem identifier
    fs_id: FileSystemId,
    /// Root directory node
    root: IrqRwSpinLock<Arc<TmpNode>>,
    /// Memory limit (0 = unlimited)
    memory_limit: usize,
    /// Current memory usage
    current_memory: IrqSpinLock<usize>,
    /// Next file ID generator
    next_file_id: IrqSpinLock<u64>,
    /// Filesystem name
    name: String,
}

impl TmpFS {
    /// Create a new TmpFS instance (two-phase initialization)
    pub fn new(memory_limit: usize) -> Arc<Self> {
        let root = Arc::new(TmpNode::new_directory("/".to_string(), 1));
        let fs = Arc::new(Self {
            fs_id: FileSystemId::new(),
            root: IrqRwSpinLock::new(Arc::clone(&root)),
            memory_limit,
            current_memory: IrqSpinLock::new(0),
            next_file_id: IrqSpinLock::new(2), // Start from 2, root is 1
            name: "tmpfs_v2".to_string(),
        });
        let fs_weak = Arc::downgrade(&(fs.clone() as Arc<dyn FileSystemOperations>));
        root.set_filesystem(fs_weak);
        debug_assert!(
            root.filesystem().is_some(),
            "TmpFS root node's filesystem() is None after set_filesystem"
        );
        fs
    }

    /// Apply the initial identity of the filesystem root. Linux tmpfs takes
    /// these as mount options, so init can create a private mount point whose
    /// first entries are owned by a specific principal/group with a fixed mode.
    fn set_root_identity(
        &self,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> Result<(), FileSystemError> {
        if mode.is_some_and(|mode| mode & !0o7777 != 0) {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidOperation,
                "Invalid tmpfs mode",
            ));
        }
        let root = self.root.read().clone();
        if let Some(mode) = mode {
            root.update_access(|access| access.mode = mode);
        }
        if uid.is_some() || gid.is_some() {
            root.update_access(|access| {
                if let Some(uid) = uid {
                    access.owner.principal = crate::shield::identity::Principal(uid);
                }
                if let Some(gid) = gid {
                    access.owner.group = crate::shield::identity::Group(gid);
                }
            });
        }
        Ok(())
    }

    /// VFS v2 driver registration API: create from option string
    /// Example option: "mem=1048576" etc.
    pub fn create_from_option_string(option: Option<&str>) -> Arc<dyn FileSystemOperations> {
        let mut memory_limit = 0;
        if let Some(opt) = option {
            for part in opt.split(',') {
                let part = part.trim();
                if let Some(mem_str) = part.strip_prefix("mem=") {
                    if let Ok(val) = mem_str.parse::<usize>() {
                        memory_limit = val;
                    }
                }
            }
        }
        TmpFS::new(memory_limit) as Arc<dyn FileSystemOperations>
    }

    /// Generate next unique file ID
    fn generate_file_id(&self) -> u64 {
        let mut next_id = self.next_file_id.lock();
        let id = *next_id;
        *next_id += 1;
        id
    }

    /// Reserve memory usage.
    fn reserve_memory_usage(&self, bytes: usize) -> Result<(), FileSystemError> {
        if self.memory_limit == 0 || bytes == 0 {
            return Ok(());
        }

        let mut current = self.current_memory.lock();
        let Some(next) = current.checked_add(bytes) else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NoSpace,
                "TmpFS memory limit exceeded",
            ));
        };
        if next > self.memory_limit {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NoSpace,
                "TmpFS memory limit exceeded",
            ));
        }
        *current = next;
        Ok(())
    }

    /// Subtract from memory usage
    fn subtract_memory_usage(&self, bytes: usize) {
        if self.memory_limit > 0 {
            let mut current = self.current_memory.lock();
            *current = current.saturating_sub(bytes);
        }
    }
}

impl FileSystemOperations for TmpFS {
    fn preserves_creation_access(&self) -> bool {
        true
    }

    fn fs_id(&self) -> FileSystemId {
        self.fs_id
    }

    fn supports_retained_node_identity(&self) -> bool {
        true
    }

    fn lookup(
        &self,
        parent_node: &Arc<dyn VfsNode>,
        name: &String,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        // Downcast to TmpNode
        let tmp_node = parent_node
            .as_any()
            .downcast_ref::<TmpNode>()
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Invalid node type for TmpFS",
                )
            })?;

        // Check if parent is a directory
        if tmp_node.file_type() != FileType::Directory {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Parent is not a directory",
            ));
        }

        // Handle special directory entries
        match name.as_str() {
            "." => {
                // Current directory - return self
                return Ok(Arc::clone(&parent_node));
            }
            ".." => {
                // Parent directory - try to handle within filesystem
                if let Some(parent_weak) = &tmp_node.parent() {
                    if let Some(parent) = parent_weak.upgrade() {
                        // crate::println!("TmpFS lookup: found parent node {:?}", parent);
                        // Return parent node within this filesystem
                        return Ok(parent as Arc<dyn VfsNode>);
                    }
                }
            }
            _ => {
                // Regular lookup
            }
        }

        // Look up child in directory
        let children = tmp_node.children.read();
        if let Some(child_node) = children.get(name) {
            Ok(Arc::clone(child_node) as Arc<dyn VfsNode>)
        } else {
            Err(FileSystemError::new(
                FileSystemErrorKind::NotFound,
                "File not found",
            ))
        }
    }

    fn open(
        &self,
        node: &Arc<dyn VfsNode>,
        _flags: u32,
    ) -> Result<Arc<dyn FileObject>, FileSystemError> {
        let tmp_node = Arc::downcast::<TmpNode>(node.clone()).map_err(|_| {
            FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Invalid node type for TmpFS",
            )
        })?;

        let file_object = match tmp_node.file_type() {
            FileType::RegularFile => TmpFileObject::new_regular(tmp_node),
            FileType::Directory => TmpFileObject::new_directory(tmp_node),
            FileType::CharDevice(info) | FileType::BlockDevice(info) => {
                TmpFileObject::new_device(tmp_node, info)?
            }
            FileType::Socket(info) => TmpFileObject::new_socket(tmp_node, info),
            _ => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Unsupported file type for open",
                ));
            }
        };

        Ok(Arc::new(file_object))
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
        let tmp_parent = Arc::downcast::<TmpNode>(parent_node.clone()).map_err(|_| {
            FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Invalid node type for TmpFS",
            )
        })?;

        // Check if parent is a directory
        if tmp_parent.file_type() != FileType::Directory {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Parent is not a directory",
            ));
        }
        // Check if file already exists
        {
            let children = tmp_parent.children.read();
            if children.contains_key(name) {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::AlreadyExists,
                    "File already exists",
                ));
            }
        }
        // Generate file ID
        let file_id = self.generate_file_id();
        // Validate the parent filesystem reference before reserving memory.
        let fs_ref = parent_node.filesystem().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Parent node does not have a filesystem reference",
            )
        })?;
        if fs_ref.upgrade().is_none() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Parent node's filesystem reference is dead (cannot upgrade)",
            ));
        }

        let new_node = match file_type {
            FileType::RegularFile => Arc::new(TmpNode::new_file(name.clone().to_string(), file_id)),
            FileType::Directory => {
                Arc::new(TmpNode::new_directory(name.clone().to_string(), file_id))
            }
            FileType::SymbolicLink(target_path) => {
                // Account for memory usage (target path length)
                self.reserve_memory_usage(target_path.len())?;
                Arc::new(TmpNode::new_symlink(
                    name.clone().to_string(),
                    target_path,
                    file_id,
                ))
            }
            FileType::CharDevice(_) | FileType::BlockDevice(_) | FileType::Socket(_) => Arc::new(
                TmpNode::new_device(name.clone().to_string(), file_type, file_id),
            ),
            _ => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Unsupported file type for creation",
                ));
            }
        };
        new_node.metadata.write().permissions = FilePermission::Inode(access);
        // After creation, set the filesystem reference.
        if let Some(tmp_node) = new_node.as_any().downcast_ref::<TmpNode>() {
            tmp_node.set_filesystem(fs_ref);
        }
        if let Some(acl) = acl {
            crate::shield::access::acl_permissions(acl, None).map_err(|_| {
                FileSystemError::new(FileSystemErrorKind::InvalidData, "Invalid creation ACL")
            })?;
            new_node
                .store_xattr(scarlet_abi::shield::FILE_ACCESS_ACL, acl, SetMode::Create)
                .map_err(|_| {
                    FileSystemError::new(
                        FileSystemErrorKind::NoSpace,
                        "Cannot initialize inode ACL",
                    )
                })?;
        }
        if let Some(label) = label {
            label.initialize(new_node.as_ref()).map_err(|reason| {
                FileSystemError::new(FileSystemErrorKind::PermissionDenied, reason)
            })?;
        }
        // Add to parent directory
        {
            let mut children = tmp_parent.children.write();
            new_node.set_parent(Arc::downgrade(&tmp_parent));
            children.insert(name.clone(), Arc::clone(&new_node) as Arc<dyn VfsNode>);
        }

        Ok(new_node)
    }

    /// Create a hard link to an existing file
    ///
    /// This function creates a new directory entry (hard link) for an existing file.
    /// Both the link and the target must be in the same filesystem.
    /// The link count of the target file is incremented.
    /// Returns the target node (the same inode as the original file).
    fn create_hardlink(
        &self,
        link_parent: &Arc<dyn VfsNode>,
        link_name: &String,
        target_node: &Arc<dyn VfsNode>,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        let _change = crate::fs::vfs_v2::manager::NamespaceChange;
        // Check that both parent and target are TmpNodes
        let tmp_parent = link_parent
            .as_any()
            .downcast_ref::<TmpNode>()
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Invalid parent node type for TmpFS",
                )
            })?;

        let tmp_target = target_node
            .as_any()
            .downcast_ref::<TmpNode>()
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Invalid target node type for TmpFS",
                )
            })?;

        // Check that parent is a directory
        if tmp_parent.file_type() != FileType::Directory {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Parent is not a directory",
            ));
        }

        // Check that target is a regular file (no directory hard links)
        if tmp_target.file_type() != FileType::RegularFile {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidOperation,
                "Cannot create hard link to non-regular file",
            ));
        }

        // Check if link name already exists
        {
            let children = tmp_parent.children.read();
            if children.contains_key(link_name) {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::FileExists,
                    "Link name already exists",
                ));
            }
        }

        // For TmpFS, hard links are just additional references to the same TmpNode
        // Update the link count in metadata
        {
            let mut metadata = tmp_target.metadata.write();
            metadata.link_count += 1;
        }

        // Add the target node to the parent directory under the new name
        {
            let mut children = tmp_parent.children.write();
            children.insert(link_name.clone(), Arc::clone(target_node));
        }

        // Return the same target node (hard link shares the same inode)
        Ok(Arc::clone(target_node))
    }

    fn rename(
        &self,
        old_parent: &Arc<dyn VfsNode>,
        old_name: &String,
        new_parent: &Arc<dyn VfsNode>,
        new_name: &String,
    ) -> Result<(), FileSystemError> {
        let _change = crate::fs::vfs_v2::manager::NamespaceChange;
        let tmp_old_parent = old_parent
            .as_any()
            .downcast_ref::<TmpNode>()
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Invalid old parent node type for TmpFS",
                )
            })?;

        let tmp_new_parent = new_parent
            .as_any()
            .downcast_ref::<TmpNode>()
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Invalid new parent node type for TmpFS",
                )
            })?;

        // Both parents must be directories
        if tmp_old_parent.file_type() != FileType::Directory {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Source parent is not a directory",
            ));
        }
        if tmp_new_parent.file_type() != FileType::Directory {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Destination parent is not a directory",
            ));
        }

        let same_parent = Arc::ptr_eq(old_parent, new_parent);

        // No-op: same parent and same name
        if same_parent && old_name == new_name {
            return Ok(());
        }

        if same_parent {
            // Rename within the same directory — one lock covers everything
            let mut children = tmp_old_parent.children.write();

            let node = children.remove(old_name).ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::NotFound, "Source not found")
            })?;

            // Validate compatibility with an existing destination entry
            if let Some(existing) = children.get(new_name) {
                let src_is_dir = node
                    .as_any()
                    .downcast_ref::<TmpNode>()
                    .map(|n| n.file_type() == FileType::Directory)
                    .unwrap_or(false);
                let dst_is_dir = existing
                    .as_any()
                    .downcast_ref::<TmpNode>()
                    .map(|n| n.file_type() == FileType::Directory)
                    .unwrap_or(false);

                if src_is_dir && !dst_is_dir {
                    // Restore and fail
                    children.insert(old_name.clone(), node);
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::NotADirectory,
                        "Destination exists and is not a directory",
                    ));
                }
                if !src_is_dir && dst_is_dir {
                    children.insert(old_name.clone(), node);
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IsADirectory,
                        "Destination is a directory",
                    ));
                }
                if dst_is_dir {
                    let existing_tmp = existing
                        .as_any()
                        .downcast_ref::<TmpNode>()
                        .expect("Destination node should be TmpNode");
                    if !existing_tmp.children.read().is_empty() {
                        children.insert(old_name.clone(), node);
                        return Err(FileSystemError::new(
                            FileSystemErrorKind::DirectoryNotEmpty,
                            "Destination directory is not empty",
                        ));
                    }
                }
            }

            // Update internal name stored in the node
            if let Some(tmp_node) = node.as_any().downcast_ref::<TmpNode>() {
                *tmp_node.name.write() = new_name.clone();
            }

            // Insert under the new name (atomically replaces any existing entry)
            children.insert(new_name.clone(), node);
        } else {
            // Moving to a different directory
            // Read the source node first (no locks held yet)
            let node = {
                let old_children = tmp_old_parent.children.read();
                old_children.get(old_name).cloned().ok_or_else(|| {
                    FileSystemError::new(FileSystemErrorKind::NotFound, "Source not found")
                })?
            };

            // Validate destination compatibility
            {
                let new_children = tmp_new_parent.children.read();
                if let Some(existing) = new_children.get(new_name) {
                    let src_is_dir = node
                        .as_any()
                        .downcast_ref::<TmpNode>()
                        .map(|n| n.file_type() == FileType::Directory)
                        .unwrap_or(false);
                    let dst_is_dir = existing
                        .as_any()
                        .downcast_ref::<TmpNode>()
                        .map(|n| n.file_type() == FileType::Directory)
                        .unwrap_or(false);

                    if src_is_dir && !dst_is_dir {
                        return Err(FileSystemError::new(
                            FileSystemErrorKind::NotADirectory,
                            "Destination exists and is not a directory",
                        ));
                    }
                    if !src_is_dir && dst_is_dir {
                        return Err(FileSystemError::new(
                            FileSystemErrorKind::IsADirectory,
                            "Destination is a directory",
                        ));
                    }
                    if dst_is_dir {
                        let existing_tmp = existing
                            .as_any()
                            .downcast_ref::<TmpNode>()
                            .expect("Destination node should be TmpNode");
                        if !existing_tmp.children.read().is_empty() {
                            return Err(FileSystemError::new(
                                FileSystemErrorKind::DirectoryNotEmpty,
                                "Destination directory is not empty",
                            ));
                        }
                    }
                }
            }

            // Update internal node name
            if let Some(tmp_node) = node.as_any().downcast_ref::<TmpNode>() {
                *tmp_node.name.write() = new_name.clone();
            }

            // Remove from old parent
            {
                let mut old_children = tmp_old_parent.children.write();
                old_children.remove(old_name);
            }

            // Insert into new parent (replaces any existing destination entry)
            {
                let mut new_children = tmp_new_parent.children.write();
                new_children.insert(new_name.clone(), node);
            }
        }

        Ok(())
    }

    fn remove(&self, parent_node: &Arc<dyn VfsNode>, name: &String) -> Result<(), FileSystemError> {
        let _change = crate::fs::vfs_v2::manager::NamespaceChange;
        let tmp_parent = parent_node
            .as_any()
            .downcast_ref::<TmpNode>()
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Invalid node type for TmpFS",
                )
            })?;

        // Check if parent is a directory
        if tmp_parent.file_type() != FileType::Directory {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Parent is not a directory",
            ));
        }

        let removed_node = {
            let mut children = tmp_parent.children.write();
            let node = children.get(name).ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::NotFound, "File not found")
            })?;
            if let Some(tmp_node) = node.as_any().downcast_ref::<TmpNode>() {
                if tmp_node.file_type() == FileType::Directory
                    && !tmp_node.children.read().is_empty()
                {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::DirectoryNotEmpty,
                        "Directory not empty",
                    ));
                }
                let mut metadata = tmp_node.metadata.write();
                metadata.link_count = metadata.link_count.saturating_sub(1);
            }
            children.remove(name).expect("checked directory entry")
        };
        // The directory entry is gone, but open descriptions (including dup),
        // mappings and other node references still own its data and quota.
        // Reclaim only when TmpNode itself is finally dropped, outside the
        // parent directory lock. A recreated pathname gets a distinct CacheId.
        drop(removed_node);

        Ok(())
    }

    fn readdir(
        &self,
        node: &Arc<dyn VfsNode>,
    ) -> Result<Vec<DirectoryEntryInternal>, FileSystemError> {
        let tmp_node = node.as_any().downcast_ref::<TmpNode>().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Invalid node type for TmpFS",
            )
        })?;

        // Check if it's a directory
        if tmp_node.file_type() != FileType::Directory {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Not a directory",
            ));
        }

        let mut entries = Vec::new();
        let children = tmp_node.children.read();

        for (name, child_node) in children.iter() {
            if let Some(child_tmp_node) = child_node.as_any().downcast_ref::<TmpNode>() {
                let metadata = child_tmp_node.metadata.read();
                entries.push(DirectoryEntryInternal {
                    name: name.clone(),
                    file_type: child_tmp_node.file_type.read().clone(),
                    file_id: metadata.file_id,
                });
            }
        }

        Ok(entries)
    }

    fn root_node(&self) -> Arc<dyn VfsNode> {
        Arc::clone(&*self.root.read()) as Arc<dyn VfsNode>
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// TmpNode represents a file, directory, or device node in TmpFS.
///
/// Each node contains metadata, content (for symlinks), children (for directories),
/// and references to its parent and filesystem. All fields are protected by locks for thread safety.
pub struct TmpNode {
    labels: Arc<crate::shield::file::Labels>,
    /// File name
    name: IrqRwSpinLock<String>,
    /// File type
    file_type: IrqRwSpinLock<FileType>,
    /// File metadata
    metadata: IrqRwSpinLock<FileMetadata>,
    /// Serializes regular-file data and size changes across all open handles.
    data_lock: Mutex<()>,
    /// File content (for symlinks)
    content: IrqRwSpinLock<Vec<u8>>,
    /// Attributes follow the inode, including open-but-unlinked files.
    xattrs: IrqRwSpinLock<BTreeMap<Vec<u8>, Vec<u8>>>,
    /// Child nodes (for directories)
    children: IrqRwSpinLock<BTreeMap<String, Arc<dyn VfsNode>>>,
    /// Parent node (weak reference to avoid cycles)
    parent: IrqRwSpinLock<Option<Weak<TmpNode>>>,
    /// Reference to filesystem (`Weak<dyn FileSystemOperations>`)
    filesystem: IrqRwSpinLock<Option<Weak<dyn FileSystemOperations>>>,
    /// Cache identity survives filesystem teardown; page ownership follows the
    /// node's lifetime, never the lifetime of an individual directory entry.
    cache_id: IrqRwSpinLock<Option<crate::fs::vfs_v2::cache::CacheId>>,
}

impl Drop for TmpNode {
    fn drop(&mut self) {
        if let Some(filesystem) = self.filesystem().and_then(|weak| weak.upgrade()) {
            if let Some(tmpfs) = filesystem.as_any().downcast_ref::<TmpFS>() {
                tmpfs.subtract_memory_usage(
                    self.xattrs
                        .read()
                        .iter()
                        .map(|(k, v)| k.len() + v.len())
                        .sum(),
                );
            }
        }
        let metadata = self.metadata.read();
        if metadata.file_type == FileType::RegularFile {
            if let Some(cache_id) = *self.cache_id.read() {
                PageCacheManager::global().retire_object(cache_id);
            }
        }
        if matches!(
            metadata.file_type,
            FileType::RegularFile | FileType::SymbolicLink(_)
        ) {
            if let Some(filesystem) = self.filesystem().and_then(|weak| weak.upgrade()) {
                if let Some(tmpfs) = filesystem.as_any().downcast_ref::<TmpFS>() {
                    tmpfs.subtract_memory_usage(metadata.size);
                }
            }
        }
    }
}

impl Debug for TmpNode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TmpNode")
            .field("name", &self.name.read())
            .field("file_type", &self.file_type.read())
            .field("metadata", &self.metadata.read())
            .field(
                "parent",
                &self.parent.read().as_ref().map(|p| p.strong_count()),
            )
            .finish()
    }
}

impl TmpNode {
    fn store_xattr(&self, name: &[u8], value: &[u8], mode: SetMode) -> Result<(), XattrError> {
        xattr::validate_name(name)?;
        if value.len() > xattr::MAX_VALUE {
            return Err(XattrError::TooLarge);
        }
        let mut attrs = self.xattrs.write();
        let old = attrs.get(name);
        match (mode, old.is_some()) {
            (SetMode::Create, true) => return Err(XattrError::Exists),
            (SetMode::Replace, false) => return Err(XattrError::Missing),
            _ => (),
        }
        let old_size = old.map_or(0, |v| name.len() + v.len());
        let new_size = name.len() + value.len();
        let used: usize = attrs.iter().map(|(k, v)| k.len() + v.len()).sum();
        if used - old_size + new_size > xattr::MAX_NODE_BYTES
            || (old.is_none() && attrs.len() == xattr::MAX_NODE_ATTRIBUTES)
        {
            return Err(XattrError::NoSpace);
        }
        let fs = self
            .filesystem()
            .and_then(|weak| weak.upgrade())
            .ok_or(XattrError::Unsupported)?;
        let tmpfs = fs
            .as_any()
            .downcast_ref::<TmpFS>()
            .ok_or(XattrError::Unsupported)?;
        tmpfs
            .reserve_memory_usage(new_size.saturating_sub(old_size))
            .map_err(|_| XattrError::NoSpace)?;
        attrs.insert(name.to_vec(), value.to_vec());
        tmpfs.subtract_memory_usage(old_size.saturating_sub(new_size));
        Ok(())
    }

    fn update_access<R>(&self, change: impl FnOnce(&mut InodeAccess) -> R) -> R {
        let mut metadata = self.metadata.write();
        let FilePermission::Inode(access) = &mut metadata.permissions else {
            unreachable!("tmpfs inode without ownership")
        };
        change(access)
    }

    /// Create a new regular file node
    pub fn new_file(name: String, file_id: u64) -> Self {
        let now = crate::time::system_time_s().unwrap_or(0);
        Self {
            name: IrqRwSpinLock::new(name),
            file_type: IrqRwSpinLock::new(FileType::RegularFile),
            metadata: IrqRwSpinLock::new(FileMetadata {
                file_type: FileType::RegularFile,
                size: 0,
                permissions: FilePermission::Inode(InodeAccess::for_creation(0o644)),
                created_time: now,
                modified_time: now,
                accessed_time: now,
                file_id,
                link_count: 1,
            }),
            data_lock: Mutex::new(()),
            content: IrqRwSpinLock::new(Vec::new()),
            labels: crate::shield::file::Labels::new(),
            xattrs: IrqRwSpinLock::new(BTreeMap::new()),
            children: IrqRwSpinLock::new(BTreeMap::new()),
            parent: IrqRwSpinLock::new(None), // No parent initially
            filesystem: IrqRwSpinLock::new(None),
            cache_id: IrqRwSpinLock::new(None),
        }
    }

    /// Create a new directory node
    pub fn new_directory(name: String, file_id: u64) -> Self {
        let now = crate::time::system_time_s().unwrap_or(0);
        Self {
            name: IrqRwSpinLock::new(name),
            file_type: IrqRwSpinLock::new(FileType::Directory),
            metadata: IrqRwSpinLock::new(FileMetadata {
                file_type: FileType::Directory,
                size: 0,
                permissions: FilePermission::Inode(InodeAccess::for_creation(0o755)),
                created_time: now,
                modified_time: now,
                accessed_time: now,
                file_id,
                link_count: 1,
            }),
            data_lock: Mutex::new(()),
            content: IrqRwSpinLock::new(Vec::new()),
            labels: crate::shield::file::Labels::new(),
            xattrs: IrqRwSpinLock::new(BTreeMap::new()),
            children: IrqRwSpinLock::new(BTreeMap::new()),
            parent: IrqRwSpinLock::new(None), // No parent initially
            filesystem: IrqRwSpinLock::new(None),
            cache_id: IrqRwSpinLock::new(None),
        }
    }

    /// Create a new device file node
    pub fn new_device(name: String, file_type: FileType, file_id: u64) -> Self {
        let now = crate::time::system_time_s().unwrap_or(0);
        Self {
            name: IrqRwSpinLock::new(name),
            file_type: IrqRwSpinLock::new(file_type.clone()),
            metadata: IrqRwSpinLock::new(FileMetadata {
                file_type,
                size: 0,
                permissions: FilePermission::Inode(InodeAccess::for_creation(0o666)),
                created_time: now,
                modified_time: now,
                accessed_time: now,
                file_id,
                link_count: 1,
            }),
            data_lock: Mutex::new(()),
            content: IrqRwSpinLock::new(Vec::new()),
            labels: crate::shield::file::Labels::new(),
            xattrs: IrqRwSpinLock::new(BTreeMap::new()),
            children: IrqRwSpinLock::new(BTreeMap::new()),
            parent: IrqRwSpinLock::new(None), // No parent initially
            filesystem: IrqRwSpinLock::new(None),
            cache_id: IrqRwSpinLock::new(None),
        }
    }

    /// Create a new symbolic link node
    pub fn new_symlink(name: String, target: String, file_id: u64) -> Self {
        let now = crate::time::system_time_s().unwrap_or(0);
        Self {
            name: IrqRwSpinLock::new(name),
            file_type: IrqRwSpinLock::new(FileType::SymbolicLink(target.clone())),
            metadata: IrqRwSpinLock::new(FileMetadata {
                file_type: FileType::SymbolicLink(target.clone()),
                size: target.len(),
                permissions: FilePermission::Inode(InodeAccess::for_creation(0o777)),
                created_time: now,
                modified_time: now,
                accessed_time: now,
                file_id,
                link_count: 1,
            }),
            data_lock: Mutex::new(()),
            // Store symlink target in content as UTF-8 bytes
            content: IrqRwSpinLock::new(target.into_bytes()),
            labels: crate::shield::file::Labels::new(),
            xattrs: IrqRwSpinLock::new(BTreeMap::new()),
            children: IrqRwSpinLock::new(BTreeMap::new()),
            parent: IrqRwSpinLock::new(None), // No parent initially
            filesystem: IrqRwSpinLock::new(None),
            cache_id: IrqRwSpinLock::new(None),
        }
    }

    /// Set the filesystem reference for this node
    pub fn set_filesystem(&self, fs: Weak<dyn FileSystemOperations>) {
        if let Some(filesystem) = fs.upgrade() {
            let file_id = self.metadata.read().file_id & 0xFFFF_FFFF;
            *self.cache_id.write() = Some(crate::fs::vfs_v2::cache::CacheId::new(
                (filesystem.fs_id().get() << 32) | file_id,
            ));
        }
        *self.filesystem.write() = Some(fs);
    }

    /// Update file size in metadata
    pub fn update_size(&self, new_size: u64) {
        self.metadata.write().size = new_size as usize;
        self.record_modified();
    }

    fn record_modified(&self) {
        if let Some(now) = crate::time::system_time_s() {
            self.metadata.write().modified_time = now;
        }
    }

    fn record_accessed(&self) {
        if let Some(now) = crate::time::system_time_s() {
            self.metadata.write().accessed_time = now;
        }
    }

    /// Set parent reference for this node
    pub fn set_parent(&self, parent: Weak<TmpNode>) {
        self.parent.write().replace(parent);
    }

    /// Check if this node is the root of the filesystem
    pub fn is_filesystem_root(&self) -> bool {
        self.parent.read().is_none()
    }

    /// Get the file name
    pub fn name(&self) -> String {
        self.name.read().clone()
    }

    /// Get the file type
    pub fn file_type(&self) -> FileType {
        self.file_type.read().clone()
    }

    /// Get the filesystem reference
    pub fn filesystem(&self) -> Option<Weak<dyn FileSystemOperations>> {
        self.filesystem.read().clone()
    }

    /// Get the parent node
    pub fn parent(&self) -> Option<Weak<TmpNode>> {
        self.parent.read().clone()
    }
}

impl VfsNode for TmpNode {
    fn inode_security(
        &self,
    ) -> Result<Option<crate::shield::access::InodeSecurity>, FileSystemError> {
        use crate::shield::access::InodeSecurity;
        let metadata = self.metadata.read();
        Ok(Some(InodeSecurity {
            access: metadata.permissions.inode().unwrap(),
            directory: metadata.file_type == FileType::Directory,
            acl: self
                .xattrs
                .read()
                .get(scarlet_abi::shield::FILE_ACCESS_ACL)
                .cloned(),
        }))
    }

    fn shield_labels(&self) -> Option<Arc<crate::shield::file::Labels>> {
        Some(self.labels.clone())
    }

    fn owner_identity(&self) -> Option<crate::shield::identity::ActiveIdentity> {
        self.metadata
            .read()
            .permissions
            .inode()
            .map(|access| access.owner)
    }
    fn set_mode(&self, mode: u32) -> Result<(), FileSystemError> {
        crate::shield::access::check_domain(self, scarlet_abi::shield::VFS_CHANGE_ATTRIBUTES)?;
        self.update_access(|access| {
            access.check_chmod()?;
            access.mode = mode & 0o7777;
            Ok(())
        })
    }
    fn set_owner_identity(
        &self,
        principal: Option<crate::shield::identity::Principal>,
        group: Option<crate::shield::identity::Group>,
    ) -> Result<(), FileSystemError> {
        crate::shield::access::check_domain(self, scarlet_abi::shield::VFS_CHANGE_ATTRIBUTES)?;
        let task = crate::task::mytask().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::PermissionDenied,
                "Owner authority required",
            )
        })?;
        self.update_access(|access| {
            let current = &mut access.owner;
            if !task
                .credentials
                .read()
                .permits_owner_change(*current, principal, group)
            {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::PermissionDenied,
                    "Owner change denied",
                ));
            }
            if let Some(principal) = principal {
                current.principal = principal;
            }
            if let Some(group) = group {
                current.group = group;
            }
            Ok(())
        })
    }

    fn get_xattr(&self, name: &[u8]) -> Result<Vec<u8>, XattrError> {
        xattr::validate_name(name)?;
        self.xattrs
            .read()
            .get(name)
            .cloned()
            .ok_or(XattrError::Missing)
    }

    fn list_xattrs(&self) -> Result<Vec<Vec<u8>>, XattrError> {
        Ok(self.xattrs.read().keys().cloned().collect())
    }

    fn set_xattr(&self, name: &[u8], value: &[u8], mode: SetMode) -> Result<(), XattrError> {
        let _owner_guard = if name == scarlet_abi::shield::FILE_ACCESS_ACL {
            crate::shield::access::check_domain(self, scarlet_abi::shield::VFS_CHANGE_ATTRIBUTES)
                .map_err(|_| XattrError::PermissionDenied)?;
            let metadata = self.metadata.read();
            metadata
                .permissions
                .inode()
                .unwrap()
                .check_chmod()
                .map_err(|_| XattrError::PermissionDenied)?;
            crate::shield::access::acl_permissions(value, None)?;
            Some(metadata)
        } else {
            None
        };
        self.store_xattr(name, value, mode)
    }

    fn remove_xattr(&self, name: &[u8]) -> Result<(), XattrError> {
        let _owner_guard = if name == scarlet_abi::shield::FILE_ACCESS_ACL {
            crate::shield::access::check_domain(self, scarlet_abi::shield::VFS_CHANGE_ATTRIBUTES)
                .map_err(|_| XattrError::PermissionDenied)?;
            let metadata = self.metadata.read();
            metadata
                .permissions
                .inode()
                .unwrap()
                .check_chmod()
                .map_err(|_| XattrError::PermissionDenied)?;
            Some(metadata)
        } else {
            None
        };
        xattr::validate_name(name)?;
        let fs = self
            .filesystem()
            .and_then(|weak| weak.upgrade())
            .ok_or(XattrError::Unsupported)?;
        let tmpfs = fs
            .as_any()
            .downcast_ref::<TmpFS>()
            .ok_or(XattrError::Unsupported)?;
        let mut attrs = self.xattrs.write();
        let value = attrs.remove(name).ok_or(XattrError::Missing)?;
        tmpfs.subtract_memory_usage(name.len() + value.len());
        Ok(())
    }

    fn set_times(&self, times: crate::fs::FileTimeUpdate) -> Result<(), FileSystemError> {
        let mut metadata = self.metadata.write();
        if let Some(accessed) = times.accessed {
            metadata.accessed_time = accessed;
        }
        if let Some(modified) = times.modified {
            metadata.modified_time = modified;
        }
        Ok(())
    }

    fn id(&self) -> u64 {
        self.metadata.read().file_id
    }

    fn filesystem(&self) -> Option<Weak<dyn FileSystemOperations>> {
        self.filesystem.read().clone()
    }

    fn metadata(&self) -> Result<FileMetadata, FileSystemError> {
        let mut metadata = self.metadata.read().clone();
        if matches!(metadata.file_type, FileType::RegularFile)
            && let Some(fs) = self.filesystem().and_then(|weak| weak.upgrade())
        {
            let cache_id = crate::fs::vfs_v2::cache::CacheId::new(
                (fs.fs_id().get() << 32) | (metadata.file_id & 0xFFFF_FFFF),
            );
            if let Some(size) = PageCacheManager::global().cached_object_size(cache_id) {
                metadata.size = size;
            }
        }
        Ok(metadata)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn read_link(&self) -> Result<String, FileSystemError> {
        // Check if this is actually a symbolic link and return target
        match &self.file_type() {
            FileType::SymbolicLink(target) => Ok(target.clone()),
            _ => Err(FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Not a symbolic link",
            )),
        }
    }
}

/// File object for TmpFS operations
///
/// TmpFileObject represents an open file or directory in TmpFS.
///
/// It maintains the current file position and, for device files, an optional device guard.
/// For socket files, it maintains a reference to the socket object.
pub struct TmpFileObject {
    /// Reference to the TmpNode
    node: Arc<TmpNode>,

    /// Current file position
    position: IrqRwSpinLock<u64>,

    /// Optional device guard for device files
    device_guard: Option<Arc<dyn Device>>,

    /// Optional socket reference for socket files
    #[cfg(feature = "network")]
    socket_ref: Option<Arc<dyn crate::network::SocketObject>>,
    /// Page-aligned backing for private mmap operations
    mmap_backing: IrqRwSpinLock<Option<ContiguousPages>>,
    /// Byte length of the mmap backing (file size snapshot)
    mmap_backing_len: IrqSpinLock<usize>,
    /// Active mmap ranges keyed by starting virtual address
    mmap_ranges: IrqRwSpinLock<BTreeMap<usize, MmapRange>>,
}

impl TmpFileObject {
    /// Create a new file object for regular files
    pub fn new_regular(node: Arc<TmpNode>) -> Self {
        Self {
            node,
            position: IrqRwSpinLock::new(0),
            device_guard: None,
            #[cfg(feature = "network")]
            socket_ref: None,
            mmap_backing: IrqRwSpinLock::new(None),
            mmap_backing_len: IrqSpinLock::new(0),
            mmap_ranges: IrqRwSpinLock::new(BTreeMap::new()),
        }
    }

    /// Create a new file object for directories
    pub fn new_directory(node: Arc<TmpNode>) -> Self {
        Self {
            node,
            position: IrqRwSpinLock::new(0),
            device_guard: None,
            #[cfg(feature = "network")]
            socket_ref: None,
            mmap_backing: IrqRwSpinLock::new(None),
            mmap_backing_len: IrqSpinLock::new(0),
            mmap_ranges: IrqRwSpinLock::new(BTreeMap::new()),
        }
    }

    /// Create a new file object for device files
    pub fn new_device(node: Arc<TmpNode>, info: DeviceFileInfo) -> Result<Self, FileSystemError> {
        let device = crate::shield::access::device_for_open(DeviceManager::get_manager(), info)?;
        Ok(Self {
            node,
            position: IrqRwSpinLock::new(0),
            device_guard: Some(device),
            #[cfg(feature = "network")]
            socket_ref: None,
            mmap_backing: IrqRwSpinLock::new(None),
            mmap_backing_len: IrqSpinLock::new(0),
            mmap_ranges: IrqRwSpinLock::new(BTreeMap::new()),
        })
    }

    /// Create a new file object for socket files
    #[cfg(feature = "network")]
    pub fn new_socket(node: Arc<TmpNode>, info: SocketFileInfo) -> Self {
        // Try to get the socket from NetworkManager
        match NetworkManager::get_manager().get_socket(info.socket_id) {
            Some(socket) => Self {
                node,
                position: IrqRwSpinLock::new(0),
                device_guard: None,
                socket_ref: Some(socket),
                mmap_backing: IrqRwSpinLock::new(None),
                mmap_backing_len: IrqSpinLock::new(0),
                mmap_ranges: IrqRwSpinLock::new(BTreeMap::new()),
            },
            None => {
                // Socket not found in NetworkManager. This can happen in legitimate
                // scenarios (e.g. stale socket file after reboot or the socket being
                // unregistered before the file is opened). We avoid panicking here and
                // instead return a TmpFile without an associated socket so that later
                // operations can fail gracefully with a FileSystemError.
                Self {
                    node,
                    position: IrqRwSpinLock::new(0),
                    device_guard: None,
                    socket_ref: None,
                    mmap_backing: IrqRwSpinLock::new(None),
                    mmap_backing_len: IrqSpinLock::new(0),
                    mmap_ranges: IrqRwSpinLock::new(BTreeMap::new()),
                }
            }
        }
    }

    /// Socket files cannot be resolved without the network subsystem.
    #[cfg(not(feature = "network"))]
    pub fn new_socket(node: Arc<TmpNode>, _info: SocketFileInfo) -> Self {
        Self::new_regular(node)
    }

    fn ensure_mmap_backing(
        &self,
        file_size: usize,
        required_size: usize,
    ) -> Result<(), StreamError> {
        if file_size == 0 || required_size == 0 {
            return Err(StreamError::InvalidArgument);
        }

        let num_pages = (required_size + PAGE_SIZE - 1) / PAGE_SIZE;
        let mut backing_guard = self.mmap_backing.write();
        let needs_alloc = backing_guard
            .as_ref()
            .map(|buf| buf.len() < num_pages)
            .unwrap_or(true);
        if needs_alloc {
            *backing_guard = Some(ContiguousPages::new(num_pages).ok_or(StreamError::IoError)?);
        }

        let backing = backing_guard.as_mut().expect("mmap backing missing");
        *self.mmap_backing_len.lock() = file_size;

        let cache_id = self.cache_id();
        let backing_ptr = backing.as_ptr() as *mut u8;
        for page_index in 0..num_pages {
            let pinned = PageCacheManager::global()
                .pin_or_load(cache_id, page_index as u64, |paddr| {
                    unsafe {
                        core::ptr::write_bytes(phys_to_virt(paddr) as *mut u8, 0, PAGE_SIZE);
                    }
                    Ok(())
                })
                .map_err(|_| StreamError::IoError)?;
            unsafe {
                core::ptr::copy_nonoverlapping(
                    phys_to_virt(pinned.paddr()) as *const u8,
                    backing_ptr.add(page_index * PAGE_SIZE),
                    PAGE_SIZE,
                );
            }
        }

        Ok(())
    }

    fn tmpfs(&self) -> Result<Arc<dyn FileSystemOperations>, FileSystemError> {
        self.node
            .filesystem()
            .and_then(|weak| weak.upgrade())
            .ok_or_else(|| FileSystemError::new(FileSystemErrorKind::IoError, "tmpfs is gone"))
    }

    fn reserve_growth(&self, old_size: usize, new_size: usize) -> Result<usize, FileSystemError> {
        let growth = new_size.saturating_sub(old_size);
        if growth == 0 {
            return Ok(0);
        }

        let fs = self.tmpfs()?;
        let tmpfs = fs.as_any().downcast_ref::<TmpFS>().ok_or_else(|| {
            FileSystemError::new(FileSystemErrorKind::IoError, "node is not on tmpfs")
        })?;
        tmpfs.reserve_memory_usage(growth)?;
        Ok(growth)
    }

    fn release_memory_usage(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }

        let Ok(fs) = self.tmpfs() else {
            return;
        };
        if let Some(tmpfs) = fs.as_any().downcast_ref::<TmpFS>() {
            tmpfs.subtract_memory_usage(bytes);
        }
    }

    fn read_device(&self, buffer: &mut [u8]) -> Result<usize, FileSystemError> {
        if let Some(ref device_guard) = self.device_guard {
            let device_guard_ref = device_guard.as_ref();

            match device_guard_ref.device_type() {
                DeviceType::Char => {
                    if let Some(char_device) = device_guard_ref.as_char_device() {
                        let mut bytes_read = 0;
                        for byte in buffer.iter_mut() {
                            match char_device.read_byte() {
                                Some(b) => {
                                    *byte = b;
                                    bytes_read += 1;
                                }
                                None => break,
                            }
                        }
                        return Ok(bytes_read);
                    } else {
                        return Err(FileSystemError {
                            kind: FileSystemErrorKind::NotSupported,
                            message: "Device is not a character device".to_string(),
                        });
                    }
                }
                DeviceType::Block => {
                    if let Some(block_device) = device_guard_ref.as_block_device() {
                        // For block devices, we can read a single sector
                        let request = Box::new(crate::device::block::request::BlockIORequest {
                            request_type: crate::device::block::request::BlockIORequestType::Read,
                            sector: 0,
                            sector_count: 1,
                            head: 0,
                            cylinder: 0,
                            buffer: buffer.to_vec(),
                        });

                        block_device.enqueue_request(request);
                        let results = block_device.process_requests();

                        if let Some(result) = results.first() {
                            match &result.result {
                                Ok(_) => return Ok(buffer.len()),
                                Err(e) => {
                                    return Err(FileSystemError {
                                        kind: FileSystemErrorKind::IoError,
                                        message: format!("Block device read failed: {}", e),
                                    });
                                }
                            }
                        }
                        return Ok(0);
                    } else {
                        return Err(FileSystemError {
                            kind: FileSystemErrorKind::NotSupported,
                            message: "Device is not a block device".to_string(),
                        });
                    }
                }
                _ => {
                    return Err(FileSystemError {
                        kind: FileSystemErrorKind::NotSupported,
                        message: "Unsupported device type".to_string(),
                    });
                }
            }
        }

        Err(FileSystemError {
            kind: FileSystemErrorKind::NotSupported,
            message: "No device guard available".to_string(),
        })
    }

    fn read_regular_file(&self, buffer: &mut [u8]) -> Result<usize, FileSystemError> {
        let _data_guard =
            crate::object::capability::file::lock_file_operation(&self.node.data_lock)?;
        let mut pos = *self.position.read();
        let cache_id = self.cache_id();
        let file_size = PageCacheManager::global()
            .cached_object_size(cache_id)
            .unwrap_or_else(|| self.node.metadata.read().size) as u64;
        if pos >= file_size {
            return Ok(0);
        }

        let mut total_read = 0usize;
        while total_read < buffer.len() && pos < file_size {
            let page_index = (pos as usize / PAGE_SIZE) as u64;
            let offset_in_page = (pos as usize) % PAGE_SIZE;
            let pinned = PageCacheManager::global()
                .pin_or_load(cache_id, page_index, |paddr| {
                    unsafe {
                        core::ptr::write_bytes(phys_to_virt(paddr) as *mut u8, 0, PAGE_SIZE);
                    }
                    Ok(())
                })
                .map_err(|_| {
                    FileSystemError::new(FileSystemErrorKind::IoError, "tmpfs page load error")
                })?;

            unsafe {
                let src = (phys_to_virt(pinned.paddr()) as *const u8).add(offset_in_page);
                let remaining_in_page = PAGE_SIZE - offset_in_page;
                let remaining_file = (file_size - pos) as usize;
                let remaining_buf = buffer.len() - total_read;
                let chunk = core::cmp::min(
                    remaining_in_page,
                    core::cmp::min(remaining_file, remaining_buf),
                );
                core::ptr::copy_nonoverlapping(src, buffer.as_mut_ptr().add(total_read), chunk);
                total_read += chunk;
                pos += chunk as u64;
            }
        }

        *self.position.write() = pos;
        if total_read != 0 {
            self.node.record_accessed();
        }
        Ok(total_read)
    }

    fn write_device(&self, buffer: &[u8]) -> Result<usize, FileSystemError> {
        if let Some(ref device_guard) = self.device_guard {
            let device_guard_ref = device_guard.as_ref();

            match device_guard_ref.device_type() {
                DeviceType::Char => {
                    if let Some(char_device) = device_guard_ref.as_char_device() {
                        // Preserve the device's bulk-write contract, including
                        // atomicity and failures. Returning Ok(0) on a rejected
                        // nonempty write makes userspace write-all loops spin.
                        return char_device.write(buffer).map_err(|error| {
                            FileSystemError::new(FileSystemErrorKind::IoError, error)
                        });
                    } else {
                        return Err(FileSystemError {
                            kind: FileSystemErrorKind::NotSupported,
                            message: "Device is not a character device".to_string(),
                        });
                    }
                }
                DeviceType::Block => {
                    if let Some(block_device) = device_guard_ref.as_block_device() {
                        let request = Box::new(crate::device::block::request::BlockIORequest {
                            request_type: crate::device::block::request::BlockIORequestType::Write,
                            sector: 0,
                            sector_count: 1,
                            head: 0,
                            cylinder: 0,
                            buffer: buffer.to_vec(),
                        });

                        block_device.enqueue_request(request);
                        let results = block_device.process_requests();

                        if let Some(result) = results.first() {
                            match &result.result {
                                Ok(_) => return Ok(buffer.len()),
                                Err(e) => {
                                    return Err(FileSystemError {
                                        kind: FileSystemErrorKind::IoError,
                                        message: format!("Block device write failed: {}", e),
                                    });
                                }
                            }
                        }
                        return Ok(0);
                    } else {
                        return Err(FileSystemError {
                            kind: FileSystemErrorKind::NotSupported,
                            message: "Device is not a block device".to_string(),
                        });
                    }
                }
                _ => {
                    return Err(FileSystemError {
                        kind: FileSystemErrorKind::NotSupported,
                        message: "Unsupported device type".to_string(),
                    });
                }
            }
        } else {
            Err(FileSystemError {
                kind: FileSystemErrorKind::NotSupported,
                message: "No device guard available".to_string(),
            })
        }
    }

    fn write_regular_file(&self, buffer: &[u8]) -> Result<usize, StreamError> {
        let _data_guard =
            crate::object::capability::file::lock_file_operation(&self.node.data_lock)?;
        let offset =
            usize::try_from(*self.position.read()).map_err(|_| StreamError::InvalidArgument)?;
        let written = self.write_at_locked(offset, buffer)?;
        *self.position.write() = (offset + written) as u64;
        Ok(written)
    }

    /// The caller holds `node.data_lock` through cursor and size publication.
    fn write_at_locked(&self, offset: usize, buffer: &[u8]) -> Result<usize, StreamError> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let requested_end = offset
            .checked_add(buffer.len())
            .filter(|end| *end <= isize::MAX as usize)
            .ok_or_else(|| {
                StreamError::from(FileSystemError::new(
                    FileSystemErrorKind::ValueOverflow,
                    "TmpFS file size exceeds the supported signed address range",
                ))
            })?;
        let old_size = self.node.metadata.read().size;
        let reserved_growth = self
            .reserve_growth(old_size, requested_end)
            .map_err(StreamError::from)?;
        let cache_id = self.cache_id();
        let first_page = offset / PAGE_SIZE;
        let last_page = (requested_end - 1) / PAGE_SIZE;
        // Resolve every page before modifying any bytes, so a failed page
        // allocation can return an error without hiding a partial write.
        let mut pages = Vec::new();
        if pages.try_reserve_exact(last_page - first_page + 1).is_err() {
            self.release_memory_usage(reserved_growth);
            return Err(StreamError::NoSpace);
        }
        for page_index in first_page..=last_page {
            let pinned =
                match PageCacheManager::global().pin_or_load(cache_id, page_index as u64, |paddr| {
                    unsafe {
                        core::ptr::write_bytes(phys_to_virt(paddr) as *mut u8, 0, PAGE_SIZE);
                    }
                    Ok(())
                }) {
                    Ok(pinned) => pinned,
                    Err(_) => {
                        self.release_memory_usage(reserved_growth);
                        return Err(StreamError::IoError);
                    }
                };
            pages.push(pinned);
        }
        let mut written = 0;
        for page in &pages {
            let page_offset = (offset + written) % PAGE_SIZE;
            let chunk = (PAGE_SIZE - page_offset).min(buffer.len() - written);
            unsafe {
                core::ptr::copy_nonoverlapping(
                    buffer.as_ptr().add(written),
                    (phys_to_virt(page.paddr()) as *mut u8).add(page_offset),
                    chunk,
                );
            }
            page.mark_dirty();
            written += chunk;
        }
        {
            let mut meta = self.node.metadata.write();
            meta.size = meta.size.max(requested_end);
            PageCacheManager::global().record_object_size(cache_id, meta.size);
        }
        self.node.record_modified();
        Ok(written)
    }

    fn read_socket(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        #[cfg(feature = "network")]
        {
            if let Some(ref socket) = self.socket_ref {
                // Delegate read operation to the socket object
                return socket.read(buffer);
            }
        }
        let _ = buffer;
        Err(StreamError::NotSupported)
    }

    fn write_socket(&self, buffer: &[u8]) -> Result<usize, StreamError> {
        #[cfg(feature = "network")]
        {
            if let Some(ref socket) = self.socket_ref {
                // Delegate write operation to the socket object
                return socket.write(buffer);
            }
        }
        let _ = buffer;
        Err(StreamError::NotSupported)
    }
}

impl StreamOps for TmpFileObject {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        match self.node.file_type() {
            FileType::RegularFile => self.read_regular_file(buffer).map_err(StreamError::from),
            FileType::Directory => {
                // For directories, return entries in struct format
                let node = self.node.clone();
                // We need to reconstruct the path from the node structure
                // Since we don't have path stored, use the readdir logic directly

                // Create a vector to store all entries including "." and ".."
                // Add "." entry (current directory)
                let current_metadata = node.metadata.read();
                let mut all_entries = vec![crate::fs::DirectoryEntryInternal {
                    name: ".".to_string(),
                    file_type: FileType::Directory,
                    size: current_metadata.size,
                    file_id: current_metadata.file_id,
                    metadata: Some(current_metadata.clone()),
                }];

                // Add ".." entry (parent directory) - simplified to point to self for now
                all_entries.push(crate::fs::DirectoryEntryInternal {
                    name: "..".to_string(),
                    file_type: FileType::Directory,
                    size: current_metadata.size,
                    file_id: current_metadata.file_id,
                    metadata: Some(current_metadata.clone()),
                });

                // Add regular directory entries and sort by file_id
                let children = node.children.read();
                let mut regular_entries = Vec::new();
                for (name, child) in children.iter() {
                    let metadata = child.metadata().unwrap();
                    regular_entries.push(crate::fs::DirectoryEntryInternal {
                        name: name.clone(),
                        file_type: child.file_type().unwrap().clone(),
                        size: metadata.size,
                        file_id: metadata.file_id,
                        metadata: Some(metadata.clone()),
                    });
                }

                // Sort regular entries by file_id (ascending order)
                regular_entries.sort_by_key(|entry| entry.file_id);

                // Append sorted regular entries to the result
                all_entries.extend(regular_entries);

                // position is the entry index
                let position = *self.position.read() as usize;

                if position >= all_entries.len() {
                    return Ok(0); // EOF
                }

                // Get current entry (already sorted)
                let internal_entry = &all_entries[position];

                // Convert to binary format
                let dir_entry = crate::fs::DirectoryEntry::from_internal(internal_entry);

                // Calculate actual entry size
                let entry_size = dir_entry.entry_size();

                // Check buffer size
                if buffer.len() < entry_size {
                    return Err(StreamError::InvalidArgument); // Buffer too small
                }

                // Treat struct as byte array
                let entry_bytes = unsafe {
                    core::slice::from_raw_parts(&dir_entry as *const _ as *const u8, entry_size)
                };

                // Copy to buffer
                buffer[..entry_size].copy_from_slice(entry_bytes);

                // Move to next entry
                *self.position.write() += 1;

                Ok(entry_size)
            }
            FileType::CharDevice(_) | FileType::BlockDevice(_) => {
                self.read_device(buffer).map_err(StreamError::from)
            }
            FileType::Socket(_) => self.read_socket(buffer),
            _ => Err(StreamError::NotSupported),
        }
    }

    fn write(&self, buffer: &[u8]) -> Result<usize, StreamError> {
        match self.node.file_type() {
            FileType::RegularFile => self.write_regular_file(buffer),
            FileType::Directory => Err(StreamError::from(FileSystemError::new(
                FileSystemErrorKind::IsADirectory,
                "Cannot write to directory",
            ))),
            FileType::CharDevice(_) | FileType::BlockDevice(_) => {
                self.write_device(buffer).map_err(StreamError::from)
            }
            FileType::Socket(_) => self.write_socket(buffer),
            _ => Err(StreamError::NotSupported),
        }
    }
}

impl ControlOps for TmpFileObject {
    // Temporary files don't support control operations by default
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("Control operations not supported on temporary files")
    }
}

#[derive(Clone, Copy, Debug)]
struct MmapRange {
    vaddr_start: usize,
    vaddr_end: usize,
    offset: usize,
}

impl MemoryMappingOps for TmpFileObject {
    fn get_mapping_info(
        &self,
        offset: usize,
        length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        if offset % PAGE_SIZE != 0 {
            return Err("Offset not page aligned");
        }

        let cache_id = self.cache_id();
        let file_size = PageCacheManager::global()
            .cached_object_size(cache_id)
            .unwrap_or_else(|| self.node.metadata.read().size);
        if file_size == 0 || offset >= file_size {
            return Err("Offset beyond file size");
        }

        let required_size = offset.saturating_add(length).max(file_size);
        self.ensure_mmap_backing(file_size, required_size)
            .map_err(|_| "Failed to prepare mmap backing")?;

        let backing_guard = self.mmap_backing.read();
        let backing = backing_guard.as_ref().ok_or("mmap backing missing")?;
        let base = backing.as_ptr() as usize;
        let paddr = crate::vm::addr::virt_to_phys(base + offset);
        if paddr % PAGE_SIZE as u64 != 0 {
            return Err("Backing address not aligned");
        }

        Ok(crate::object::capability::MemoryMappingInfo::new(
            paddr, 0x3, false,
        ))
    }

    fn get_mapping_info_with(
        &self,
        offset: usize,
        length: usize,
        is_shared: bool,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        if is_shared {
            if offset % PAGE_SIZE != 0 {
                return Err("Offset not page aligned");
            }

            let file_size = self.node.metadata.read().size;
            if file_size == 0 || offset >= file_size {
                return Err("Offset beyond file size");
            }

            let _ = length;
            return Ok(crate::object::capability::MemoryMappingInfo::new(
                0, 0x3, true,
            ));
        }

        self.get_mapping_info(offset, length)
    }

    fn on_mapped(&self, vaddr: usize, _paddr: u64, length: usize, offset: usize) {
        if length == 0 {
            return;
        }
        let vaddr_end = vaddr.saturating_add(length - 1);
        let range = MmapRange {
            vaddr_start: vaddr,
            vaddr_end,
            offset,
        };
        self.mmap_ranges.write().insert(vaddr, range);
    }

    fn on_unmapped(&self, vaddr: usize, _length: usize) {
        // Preserve the original mapping offset across partial unmaps. The
        // remaining VMA still uses its initial vm_start for fault resolution.
    }

    fn supports_mmap(&self) -> bool {
        true
    }

    fn resolve_fault(
        &self,
        access: &crate::object::capability::memory_mapping::AccessKind,
        _page_idx: usize,
        vm_start: usize,
    ) -> core::result::Result<
        crate::object::capability::memory_mapping::ResolveFaultResult,
        crate::object::capability::memory_mapping::ResolveFaultError,
    > {
        let range = self
            .mmap_ranges
            .read()
            .get(&vm_start)
            .copied()
            .ok_or(crate::object::capability::memory_mapping::ResolveFaultError::Invalid)?;
        if access.vaddr < range.vaddr_start || access.vaddr > range.vaddr_end {
            return Err(crate::object::capability::memory_mapping::ResolveFaultError::Invalid);
        }

        let file_size = self.node.metadata.read().size;
        let file_offset = range
            .offset
            .saturating_add(access.vaddr.saturating_sub(range.vaddr_start));

        let page_index = (file_offset / PAGE_SIZE) as u64;

        let pinned = PageCacheManager::global()
            .pin_or_load(self.cache_id(), page_index, |paddr| {
                // SAFETY: paddr is a freshly-allocated page from the page cache.
                unsafe {
                    core::ptr::write_bytes(phys_to_virt(paddr) as *mut u8, 0, PAGE_SIZE);
                }
                Ok(())
            })
            .map_err(|_| crate::object::capability::memory_mapping::ResolveFaultError::Invalid)?;

        if file_offset < file_size {
            let page_start = (file_offset / PAGE_SIZE) * PAGE_SIZE;
            let page_end = page_start + PAGE_SIZE;
            if page_end > file_size {
                let zero_start = file_size - page_start;
                // SAFETY: paddr is a valid page-cache page; zero_start < PAGE_SIZE.
                unsafe {
                    core::ptr::write_bytes(
                        (phys_to_virt(pinned.paddr()) as *mut u8).add(zero_start),
                        0,
                        PAGE_SIZE - zero_start,
                    );
                }
            }
        }

        if matches!(
            access.op,
            crate::object::capability::memory_mapping::AccessOp::Store
        ) {
            pinned.mark_dirty();
        }

        Ok(
            crate::object::capability::memory_mapping::ResolveFaultResult {
                paddr_page_base: pinned.paddr(),
                is_tail: false,
            },
        )
    }
}

impl FileObject for TmpFileObject {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, StreamError> {
        if self.node.file_type() != FileType::RegularFile {
            return Err(StreamError::NotSupported);
        }

        let offset = usize::try_from(offset).map_err(|_| StreamError::InvalidArgument)?;
        let cache_id = self.cache_id();
        let file_size = PageCacheManager::global()
            .cached_object_size(cache_id)
            .unwrap_or_else(|| self.node.metadata.read().size);
        if offset >= file_size {
            return Ok(0);
        }

        let mut total_read = 0usize;
        while total_read < buffer.len() && offset + total_read < file_size {
            let absolute = offset + total_read;
            let page_index = (absolute / PAGE_SIZE) as u64;
            let offset_in_page = absolute % PAGE_SIZE;

            let pinned = PageCacheManager::global()
                .pin_or_load(cache_id, page_index, |paddr| {
                    unsafe {
                        core::ptr::write_bytes(phys_to_virt(paddr) as *mut u8, 0, PAGE_SIZE);
                    }
                    Ok(())
                })
                .map_err(|_| StreamError::IoError)?;

            unsafe {
                let src = (phys_to_virt(pinned.paddr()) as *const u8).add(offset_in_page);
                let remaining_in_page = PAGE_SIZE - offset_in_page;
                let remaining_file = file_size - (offset + total_read);
                let remaining_buf = buffer.len() - total_read;
                let chunk = core::cmp::min(
                    remaining_in_page,
                    core::cmp::min(remaining_file, remaining_buf),
                );
                core::ptr::copy_nonoverlapping(src, buffer.as_mut_ptr().add(total_read), chunk);
                total_read += chunk;
            }
        }

        if total_read != 0 {
            self.node.record_accessed();
        }
        Ok(total_read)
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> Result<usize, StreamError> {
        if self.node.file_type() != FileType::RegularFile {
            return Err(StreamError::NotSupported);
        }
        let offset = usize::try_from(offset).map_err(|_| StreamError::InvalidArgument)?;
        let _data_guard =
            crate::object::capability::file::lock_file_operation(&self.node.data_lock)?;
        self.write_at_locked(offset, buffer)
    }

    fn supports_append(&self) -> bool {
        self.node.file_type() == FileType::RegularFile
    }

    fn append(&self, buffer: &[u8]) -> Result<usize, StreamError> {
        if self.node.file_type() != FileType::RegularFile {
            return Err(StreamError::NotSupported);
        }
        if buffer.is_empty() {
            return Ok(0);
        }
        let _data_guard =
            crate::object::capability::file::lock_file_operation(&self.node.data_lock)?;
        let offset = self.node.metadata.read().size;
        let written = self.write_at_locked(offset, buffer)?;
        *self.position.write() = (offset + written) as u64;
        Ok(written)
    }

    fn seek_signed(&self, offset: i64, whence: u32) -> Result<u64, StreamError> {
        if self.node.file_type() != FileType::RegularFile {
            return Err(StreamError::NotSupported);
        }
        let _data_guard =
            crate::object::capability::file::lock_file_operation(&self.node.data_lock)?;
        let mut position = self.position.write();
        let base = match whence {
            0 => 0,
            1 => *position,
            2 => self.node.metadata.read().size as u64,
            _ => return Err(StreamError::InvalidArgument),
        };
        let next = crate::object::capability::file::checked_seek_position(base, offset)?;
        *position = next;
        Ok(next)
    }

    fn seek(&self, pos: crate::fs::SeekFrom) -> Result<u64, StreamError> {
        use crate::fs::SeekFrom;

        let _data_guard =
            crate::object::capability::file::lock_file_operation(&self.node.data_lock)?;
        let mut position = self.position.write();
        let file_size = self.node.metadata.read().size as u64;

        let new_pos = match pos {
            SeekFrom::Start(offset) => {
                if offset <= file_size {
                    offset
                } else {
                    return Err(StreamError::from(FileSystemError::new(
                        FileSystemErrorKind::NotSupported,
                        "Seek offset beyond EOF",
                    )));
                }
            }
            SeekFrom::End(offset) => {
                if offset >= 0 {
                    file_size + offset as u64
                } else {
                    file_size.saturating_sub((-offset) as u64)
                }
            }
            SeekFrom::Current(offset) => {
                if offset >= 0 {
                    *position + offset as u64
                } else {
                    position.saturating_sub((-offset) as u64)
                }
            }
        };

        *position = new_pos;
        Ok(new_pos)
    }

    fn metadata(&self) -> Result<FileMetadata, StreamError> {
        let mut metadata = self.node.metadata().map_err(StreamError::from)?;
        if let Some(size) = PageCacheManager::global().cached_object_size(self.cache_id()) {
            metadata.size = size;
        }
        Ok(metadata)
    }

    fn truncate(&self, size: u64) -> Result<(), StreamError> {
        if self.node.file_type() != FileType::RegularFile {
            return Err(StreamError::from(FileSystemError::new(
                FileSystemErrorKind::IsADirectory,
                "Cannot truncate non-regular file",
            )));
        }

        let new_size = usize::try_from(size)
            .ok()
            .filter(|size| *size <= isize::MAX as usize)
            .ok_or_else(|| {
                StreamError::from(FileSystemError::new(
                    FileSystemErrorKind::ValueOverflow,
                    "TmpFS file size exceeds the supported signed address range",
                ))
            })?;
        let _data_guard =
            crate::object::capability::file::lock_file_operation(&self.node.data_lock)?;
        let old_size = self.node.metadata.read().size;
        if new_size == old_size {
            return Ok(());
        }
        if new_size > old_size {
            self.reserve_growth(old_size, new_size)
                .map_err(StreamError::from)?;
        }

        let cache_id = self.cache_id();
        if new_size < old_size {
            PageCacheManager::global().zero_cached_tail(cache_id, new_size);
        }

        {
            let mut meta = self.node.metadata.write();
            meta.size = new_size;
            PageCacheManager::global().record_object_size(cache_id, meta.size);
        }
        if new_size < old_size {
            self.release_memory_usage(old_size - new_size);
        }
        self.node.record_modified();
        Ok(())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl PageCacheCapable for TmpFileObject {
    fn cache_id(&self) -> crate::fs::vfs_v2::cache::CacheId {
        self.node
            .cache_id
            .read()
            .expect("TmpFileObject: node has no cache identity")
    }
}

impl crate::object::capability::selectable::Selectable for TmpFileObject {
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

pub struct TmpFSDriver;

impl FileSystemDriver for TmpFSDriver {
    fn filesystem_type(&self) -> crate::fs::FileSystemType {
        crate::fs::FileSystemType::Virtual
    }

    fn create_from_memory(
        &self,
        _memory_area: &crate::vm::vmem::MemoryArea,
    ) -> Result<Arc<dyn FileSystemOperations>, FileSystemError> {
        Ok(TmpFS::new(0) as Arc<dyn FileSystemOperations>)
    }

    fn create_from_params(
        &self,
        _params: &dyn crate::fs::params::FileSystemParams,
    ) -> Result<Arc<dyn FileSystemOperations>, FileSystemError> {
        Ok(TmpFS::create_from_option_string(None))
    }

    fn create_from_option_string(
        &self,
        options: &str,
    ) -> Result<Arc<dyn FileSystemOperations>, FileSystemError> {
        // Parse tmpfs options (e.g., "size=64M")
        let mut memory_limit = 64 * 1024 * 1024;
        let (mut mode, mut uid, mut gid) = (None, None, None);
        for option in options.split(',').filter(|part| !part.is_empty()) {
            if option.starts_with("size=") || option.starts_with("mem=") {
                memory_limit = if option.starts_with("size=") {
                    parse_tmpfs_size_option(option)
                } else {
                    option
                        .strip_prefix("mem=")
                        .and_then(|value| value.parse::<usize>().ok())
                }
                .ok_or_else(|| {
                    FileSystemError::new(
                        FileSystemErrorKind::InvalidOperation,
                        "Invalid tmpfs size option",
                    )
                })?;
                if memory_limit == 0 {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::InvalidOperation,
                        "Empty tmpfs size",
                    ));
                }
                continue;
            }
            // The remaining options are mount security flags the VFS enforces
            // through its own mount constraints, plus root identity. A
            // read-only mount is a mount restriction, not a tmpfs option.
            if matches!(option, "nodev" | "noexec" | "nosuid" | "relatime" | "rw") {
                continue;
            }
            let mut parse = |prefix: &str, radix: u32| -> Result<u32, FileSystemError> {
                option
                    .strip_prefix(prefix)
                    .and_then(|value| u32::from_str_radix(value, radix).ok())
                    .ok_or_else(|| {
                        FileSystemError::new(
                            FileSystemErrorKind::InvalidOperation,
                            "Invalid tmpfs identity option",
                        )
                    })
            };
            if option.starts_with("mode=") {
                mode = Some(parse("mode=", 8)?);
            } else if option.starts_with("uid=") {
                uid = Some(parse("uid=", 10)?);
            } else if option.starts_with("gid=") {
                gid = Some(parse("gid=", 10)?);
            } else {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::InvalidOperation,
                    "Invalid or unsupported tmpfs option",
                ));
            }
        }
        let fs = TmpFS::new(memory_limit);
        fs.set_root_identity(mode, uid, gid)?;
        Ok(fs)
    }

    fn name(&self) -> &'static str {
        "tmpfs"
    }
}

/// Parse tmpfs size option from option string
///
/// Parses size option in the format "size=64M", "size=1G", etc.
/// Returns the size in bytes, or None if no valid size option is found.
fn parse_tmpfs_size_option(options: &str) -> Option<usize> {
    for option in options.split(',') {
        if let Some(size_str) = option.strip_prefix("size=") {
            // Parse size with suffix (K, M, G)
            let size_str = size_str.trim();
            if size_str.is_empty() {
                continue;
            }

            let (number_part, multiplier) = if size_str.ends_with('K') || size_str.ends_with('k') {
                (&size_str[..size_str.len() - 1], 1024)
            } else if size_str.ends_with('M') || size_str.ends_with('m') {
                (&size_str[..size_str.len() - 1], 1024 * 1024)
            } else if size_str.ends_with('G') || size_str.ends_with('g') {
                (&size_str[..size_str.len() - 1], 1024 * 1024 * 1024)
            } else {
                (size_str, 1)
            };

            if let Ok(number) = number_part.parse::<usize>() {
                return number.checked_mul(multiplier);
            }
        }
    }
    None
}

fn register_driver() {
    let fs_driver_manager = get_fs_driver_manager();
    fs_driver_manager.register_driver(Box::new(TmpFSDriver));
}

driver_initcall!(register_driver);

#[cfg(test)]
mod tests;
