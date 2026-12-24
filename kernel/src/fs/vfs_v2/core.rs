//! Core VFS v2 types and traits
//!
//! This module defines the fundamental types and traits for the new VFS architecture:
//! - VfsEntry: Represents path hierarchy nodes with caching
//! - VfsNode: Abstract interface for file entities
//! - FileSystemOperations: Driver API for filesystem operations

use crate::shield::access::{FileGrant, InodeAccess};

use crate::sync::IrqRwSpinLock;
use crate::sync::sequence::IdSequence;
use alloc::{
    collections::BTreeMap,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::fmt;
use core::sync::atomic::{AtomicU32, Ordering};
use core::{any::Any, fmt::Debug};

use super::mount_tree::MountPoint;
use crate::fs::{
    FileMetadata, FileObject, FileSystemError, FileSystemErrorKind, FileType, SeekFrom,
};
use crate::object::capability::memory_mapping::{MappingError, MappingRequest, PreparedMapping};
use crate::object::capability::selectable::{
    ReadyInterest, ReadySet, SelectWaitOutcome, Selectable,
};
use crate::object::capability::{ControlOps, MemoryMappingOps, StreamError, StreamOps};

/// DirectoryEntry structure used by readdir
#[derive(Debug, Clone)]
pub struct DirectoryEntryInternal {
    pub name: String,
    pub file_type: FileType,
    pub file_id: u64,
}

/// Globally unique identifier for a filesystem instance.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileSystemId(u64);

impl FileSystemId {
    /// Allocate a unique filesystem identity, independent of pointer width.
    /// Panics on exhaustion rather than reusing an identity still held by VFS.
    pub fn new() -> Self {
        static IDS: IdSequence = IdSequence::new();
        Self(
            IDS.reserve()
                .expect("FileSystemId identities exhausted")
                .get(),
        )
    }

    /// Get the raw u64 value.
    #[inline]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Reference to a filesystem instance
pub type FileSystemRef = Arc<dyn FileSystemOperations>;

/// VfsEntry represents a node in the VFS path hierarchy (similar to Linux dentry)
///
/// This structure represents the VFS's in-memory filesystem hierarchy graph.
/// It serves as:
/// - A "name" representation within a directory
/// - A "link" that constructs parent-child relationships in the VFS graph
/// - A cache for fast re-access to already resolved paths
///
/// VfsEntry is designed to be thread-safe and can be shared across threads.
pub struct VfsEntry {
    /// Keep ancestors alive while this entry is in use (for cwd, openat, etc.).
    /// The reverse child-cache links are weak, so this does not form a cycle.
    /// Name and parent change together on rename. Open handles and cwd retain
    /// this entry, so replacing it would leave their path hierarchy stale.
    location: IrqRwSpinLock<(String, Option<Arc<VfsEntry>>)>,

    /// Reference to the corresponding file entity (VfsNode)
    node: Arc<dyn VfsNode>,

    /// Cache of child VfsEntries for fast lookup (using Weak to prevent memory leaks)
    children: IrqRwSpinLock<BTreeMap<String, Weak<VfsEntry>>>,
}

impl VfsEntry {
    /// Create a new VfsEntry
    pub fn new(parent: Option<Weak<VfsEntry>>, name: String, node: Arc<dyn VfsNode>) -> Arc<Self> {
        // Verify that node has filesystem reference when creating VfsEntry
        debug_assert!(
            node.filesystem().is_some(),
            "VfsEntry::new - node.filesystem() is None for name '{}'",
            name
        );
        debug_assert!(
            node.filesystem().unwrap().upgrade().is_some(),
            "VfsEntry::new - node.filesystem().upgrade() failed for name '{}'",
            name
        );

        Arc::new(Self {
            location: IrqRwSpinLock::new((name, parent.and_then(|parent| parent.upgrade()))),
            node,
            children: IrqRwSpinLock::new(BTreeMap::new()),
        })
    }

    /// Get the name of this entry
    pub fn name(&self) -> String {
        self.location.read().0.clone()
    }

    /// Snapshot both parts of the location under the same lock.
    pub fn location(&self) -> (String, Option<Arc<VfsEntry>>) {
        self.location.read().clone()
    }

    /// Called with the VFS namespace mutation lock held, after driver rename.
    pub(crate) fn relocate(&self, name: String, parent: Arc<VfsEntry>) {
        *self.location.write() = (name, Some(parent));
    }

    /// Get the VfsNode for this entry
    pub fn node(&self) -> Arc<dyn VfsNode> {
        Arc::clone(&self.node)
    }

    /// Get parent VfsEntry if it exists
    pub fn parent(&self) -> Option<Arc<VfsEntry>> {
        self.location.read().1.clone()
    }

    pub fn set_parent(&self, parent: Weak<VfsEntry>) {
        self.location.write().1 = parent.upgrade();
    }

    /// Add a child to the cache
    pub fn add_child(self: &Arc<Self>, name: String, child: Arc<VfsEntry>) {
        child.set_parent(Arc::downgrade(self));
        let mut children = self.children.write();
        children.insert(name, Arc::downgrade(&child));
    }

    /// Get a child from the cache
    pub fn get_child(&self, name: &String) -> Option<Arc<VfsEntry>> {
        let mut children = self.children.write();

        // Try to upgrade the weak reference
        if let Some(weak_ref) = children.get(name) {
            if let Some(strong_ref) = weak_ref.upgrade() {
                drop(children);
                return strong_ref
                    .node
                    .cached_name_is_current()
                    .then_some(strong_ref);
            } else {
                // Clean up dead weak reference
                children.remove(name);
            }
        }

        None
    }

    /// Remove a child from the cache
    pub fn remove_child(&self, name: &String) -> Option<Arc<VfsEntry>> {
        let mut children = self.children.write();
        if let Some(weak_ref) = children.remove(name) {
            weak_ref.upgrade()
        } else {
            None
        }
    }

    /// Clean up expired weak references in the cache
    pub fn cleanup_cache(&self) {
        let mut children = self.children.write();
        children.retain(|_, weak_ref| weak_ref.strong_count() > 0);
    }
}

impl Clone for VfsEntry {
    fn clone(&self) -> Self {
        Self {
            location: IrqRwSpinLock::new(self.location()),
            node: Arc::clone(&self.node),
            children: IrqRwSpinLock::new(self.children.read().clone()),
        }
    }
}

impl fmt::Debug for VfsEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VfsEntry")
            .field("name", &self.name())
            .field("node", &self.node)
            .field("children_count", &self.children.read().len())
            .finish()
    }
}

/// VfsNode trait represents the "entity" interface for files and directories
///
/// This trait provides only basic APIs for file/directory attributes, type checks, fs reference, and downcasting.
/// All operation APIs (lookup, create, remove, open, etc.) are consolidated in FileSystemOperations for clear separation of concerns.
pub trait VfsNode: Send + Sync + Any {
    /// A filesystem whose names change outside VFS namespace operations can
    /// revalidate a positive directory entry before another lookup uses it.
    fn cached_name_is_current(&self) -> bool {
        true
    }

    /// Native labels belong to the inode rather than its pathname or an ABI.
    fn shield_labels(&self) -> Option<Arc<crate::shield::file::Labels>> {
        None
    }

    /// Read the persistent Shield label for one stable policy domain.
    /// Memory-backed nodes retain the value in inode-owned RAM metadata;
    /// persistent filesystems override these methods to use durable storage.
    fn read_label_metadata(&self, domain: &[u8; 16]) -> Result<Option<Vec<u8>>, FileSystemError> {
        let labels = self.shield_labels().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Filesystem cannot retain file labels",
            )
        })?;
        labels.read_label_metadata(domain)
    }

    /// Replace the persistent Shield label for one stable policy domain. An
    /// empty value is stored as malformed metadata, not treated as removal.
    /// The per-inode Shield transaction lock, rather than an IRQ spin lock,
    /// spans read/check/write operations that may perform disk I/O.
    fn write_label_metadata(&self, domain: &[u8; 16], value: &[u8]) -> Result<(), FileSystemError> {
        let labels = self.shield_labels().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Filesystem cannot retain file labels",
            )
        })?;
        labels.write_label_metadata(domain, value)
    }

    /// Returns the unique identifier in the filesystem
    fn id(&self) -> u64;

    /// Returns a (Weak) reference to the filesystem this node belongs to
    fn filesystem(&self) -> Option<Weak<dyn FileSystemOperations>>;

    /// Directory watches require a non-reused identity until removal retires
    /// the watch. This does not grant retained file authority or advisory locks.
    fn supports_directory_notifications(&self) -> bool {
        self.is_directory().unwrap_or(false)
            && self
                .filesystem()
                .and_then(|fs| fs.upgrade())
                .is_some_and(|fs| fs.supports_retained_node_identity())
    }

    /// Get metadata for this node
    fn metadata(&self) -> Result<FileMetadata, FileSystemError>;

    /// Filesystems with an ACL take one inode snapshot for ownership, mode and grants.
    fn inode_security(
        &self,
    ) -> Result<Option<crate::shield::access::InodeSecurity>, FileSystemError> {
        use crate::shield::access::InodeSecurity;
        let metadata = self.metadata()?;
        Ok(metadata.permissions.inode().map(|access| InodeSecurity {
            access,
            directory: metadata.file_type == FileType::Directory,
            acl: None,
        }))
    }

    fn set_mode(&self, _mode: u32) -> Result<(), FileSystemError> {
        Err(FileSystemError::new(
            FileSystemErrorKind::NotSupported,
            "Inode mode unavailable",
        ))
    }

    /// Optional native ownership metadata. Backends that expose delegation may
    /// store it and enforce changes; unsupported backends retain their current model.
    fn owner_identity(&self) -> Option<crate::shield::identity::ActiveIdentity> {
        None
    }
    fn set_owner_identity(
        &self,
        _principal: Option<crate::shield::identity::Principal>,
        _group: Option<crate::shield::identity::Group>,
    ) -> Result<(), FileSystemError> {
        Err(FileSystemError::new(
            FileSystemErrorKind::NotSupported,
            "Owner metadata unsupported",
        ))
    }

    /// Update only selected timestamps. Unsupported filesystems must fail.
    fn set_times(&self, _times: crate::fs::FileTimeUpdate) -> Result<(), FileSystemError> {
        Err(FileSystemError::new(
            FileSystemErrorKind::NotSupported,
            "Timestamp updates are unsupported",
        ))
    }

    /// Opaque inode attributes, independent of ABI and pathname lifetime.
    fn get_xattr(&self, _name: &[u8]) -> Result<Vec<u8>, super::xattr::Error> {
        Err(super::xattr::Error::Unsupported)
    }
    fn set_xattr(
        &self,
        _name: &[u8],
        _value: &[u8],
        _mode: super::xattr::SetMode,
    ) -> Result<(), super::xattr::Error> {
        Err(super::xattr::Error::Unsupported)
    }
    fn list_xattrs(&self) -> Result<Vec<Vec<u8>>, super::xattr::Error> {
        Err(super::xattr::Error::Unsupported)
    }
    fn remove_xattr(&self, _name: &[u8]) -> Result<(), super::xattr::Error> {
        Err(super::xattr::Error::Unsupported)
    }

    /// Get the file type of this node
    fn file_type(&self) -> Result<FileType, FileSystemError> {
        Ok(self.metadata()?.file_type)
    }

    /// Helper for downcasting
    fn as_any(&self) -> &dyn Any;

    /// Returns true if this node is a directory
    fn is_directory(&self) -> Result<bool, FileSystemError> {
        Ok(self.file_type()? == FileType::Directory)
    }

    /// Returns true if this node is a symbolic link
    fn is_symlink(&self) -> Result<bool, FileSystemError> {
        Ok(matches!(self.file_type()?, FileType::SymbolicLink(_)))
    }

    /// Read the target of a symbolic link (returns error if not a symlink)
    fn read_link(&self) -> Result<String, FileSystemError> {
        Err(FileSystemError::new(
            crate::fs::FileSystemErrorKind::NotSupported,
            "Not a symbolic link",
        ))
    }
}

// Impl debug for VfsNode
impl fmt::Debug for dyn VfsNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VfsNode")
            .field("id", &self.id())
            .field("file_type", &self.file_type().unwrap_or(FileType::Unknown))
            .field("metadata", &self.metadata())
            .field(
                "filesystem",
                &self
                    .filesystem()
                    .and_then(|fs| fs.upgrade().map(|fs| fs.name().to_string())),
            )
            .finish()
    }
}

/// FileSystemOperations trait defines the driver API for filesystem operations
///
/// This trait consolidates filesystem operations that were previously scattered
/// across different interfaces. It provides a clean contract between VFS and
/// filesystem drivers.
pub trait FileSystemOperations: Send + Sync {
    /// Can a copy-up publish the supplied owner, group and mode atomically?
    fn preserves_creation_access(&self) -> bool {
        false
    }

    /// Get the unique filesystem identifier.
    ///
    /// This ID is stable for the lifetime of the filesystem mount and is used
    /// in combination with file identifiers to create globally unique cache keys.
    fn fs_id(&self) -> FileSystemId;

    /// Retaining a node pins a stable inode identity across aliases and unlink.
    /// Used by native metadata authorities that must never label a reused inode.
    fn supports_retained_node_identity(&self) -> bool {
        false
    }

    /// Whether `(fs_id(), VfsNode::id())` is a safe advisory-lock identity.
    ///
    /// All aliases, including hard links, must keep the same node ID, and a
    /// live open description must prevent reuse of its inode identity. A
    /// path-based identity (such as the current overlay nodes) is insufficient.
    fn supports_advisory_locks(&self) -> bool {
        self.supports_retained_node_identity()
    }

    /// Look up a child node by name within a parent directory
    ///
    /// This is the heart of the new driver API. It takes a parent directory's
    /// VfsNode and a name, returning the child's VfsNode.
    fn lookup(
        &self,
        parent_node: &Arc<dyn VfsNode>,
        name: &String,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError>;

    /// Open a file represented by a VfsNode
    ///
    /// This method takes a VfsNode (file entity) and opens it, returning
    /// a stateful FileObject for read/write operations.
    fn open(
        &self,
        node: &Arc<dyn VfsNode>,
        flags: u32,
    ) -> Result<Arc<dyn FileObject>, FileSystemError>;

    /// Whether opening a resolved node must remain serialized with namespace mutations.
    ///
    /// The default protects drivers whose node identity can be unlinked and reused,
    /// or whose open performs path-based copy-up. A driver may return false only
    /// when the retained node pins an immutable identity independently of names.
    /// Its open callback then runs without the namespace lock and may reenter VFS
    /// (for example, to load device firmware).
    fn open_requires_namespace_lock(&self) -> bool {
        true
    }

    /// Create a new file in the specified directory
    /// Backends initialize native labels before publishing a directory entry.
    fn create_labeled(
        &self,
        parent: &Arc<dyn VfsNode>,
        name: &String,
        file_type: FileType,
        access: InodeAccess,
        label: Option<&crate::shield::file::CreateContext>,
        acl: Option<&[u8]>,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        if label.is_some() || acl.is_some() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Filesystem cannot atomically publish inode labels",
            ));
        }
        self.create(parent, name, file_type, access.mode)
    }
    fn create(
        &self,
        parent_node: &Arc<dyn VfsNode>,
        name: &String,
        file_type: FileType,
        mode: u32,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError>;

    /// Remove a file from the specified directory
    fn remove(&self, parent_node: &Arc<dyn VfsNode>, name: &String) -> Result<(), FileSystemError>;

    /// Read directory entries from a directory node
    fn readdir(
        &self,
        node: &Arc<dyn VfsNode>,
    ) -> Result<Vec<DirectoryEntryInternal>, FileSystemError>;

    /// Get the root VfsNode for this filesystem
    fn root_node(&self) -> Arc<dyn VfsNode>;

    /// Get filesystem name
    fn name(&self) -> &str;

    /// Check if filesystem is read-only
    fn is_read_only(&self) -> bool {
        false
    }

    /// Access to Any trait for downcasting
    fn as_any(&self) -> &dyn Any;

    /// Create a hard link to an existing file
    ///
    /// This method creates a hard link from `link_name` in `link_parent` to the existing
    /// file represented by `target_node`. Both the link and target will refer to the
    /// same underlying file data.
    ///
    /// # Arguments
    /// * `link_parent` - Parent directory where the link will be created
    /// * `link_name` - Name for the new hard link
    /// * `target_node` - Existing file to link to
    ///
    /// # Returns
    /// Returns the VfsNode representing the new hard link on success
    ///
    /// # Errors
    /// * `NotSupported` - Filesystem doesn't support hard links
    /// * `InvalidOperation` - Target is a directory (most filesystems don't support directory hard links)
    /// * `CrossDevice` - Target and link are on different filesystems
    /// * `FileExists` - Link name already exists in parent directory
    fn create_hardlink(
        &self,
        link_parent: &Arc<dyn VfsNode>,
        link_name: &String,
        target_node: &Arc<dyn VfsNode>,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        // TODO(scarlet): implement hard links in filesystems that have stable
        // inode/link-count mutation support. TmpFS overrides this today.
        let _ = (link_parent, link_name, target_node);
        Err(FileSystemError::new(
            FileSystemErrorKind::NotSupported,
            "Hard links not supported by this filesystem",
        ))
    }

    /// Rename or move a file or directory within the same filesystem
    ///
    /// Moves the entry named `old_name` in `old_parent` to be named `new_name` in
    /// `new_parent`. If an entry already exists at the destination it is atomically
    /// replaced, subject to the following POSIX-compatible rules:
    /// - A file may replace another file.
    /// - A directory may replace another **empty** directory.
    /// - A file may not replace a directory, and vice-versa.
    ///
    /// # Arguments
    /// * `old_parent` - Parent directory containing the source entry
    /// * `old_name`   - Name of the source entry in `old_parent`
    /// * `new_parent` - Parent directory where the entry should be placed
    /// * `new_name`   - Name for the entry in `new_parent`
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * `NotSupported`     - This filesystem does not support rename
    /// * `NotFound`         - `old_name` does not exist in `old_parent`
    /// * `IsADirectory`     - Source is a non-directory but destination is a directory
    /// * `NotADirectory`    - Source is a directory but destination is a non-directory
    /// * `DirectoryNotEmpty`- Destination is a non-empty directory
    fn rename(
        &self,
        old_parent: &Arc<dyn VfsNode>,
        old_name: &String,
        new_parent: &Arc<dyn VfsNode>,
        new_name: &String,
    ) -> Result<(), FileSystemError> {
        let _ = (old_parent, old_name, new_parent, new_name);
        Err(FileSystemError::new(
            FileSystemErrorKind::NotSupported,
            "Rename not supported by this filesystem",
        ))
    }
}

impl fmt::Debug for dyn FileSystemOperations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileSystemOperations")
            .field("name", &self.name())
            .field("root", &self.root_node())
            .finish()
    }
}

/// VfsFileObject wraps a filesystem-specific FileObject with VFS-layer information
///
/// This wrapper provides the VFS layer with access to path hierarchy information
/// while delegating actual file operations to the underlying FileSystem implementation.
struct OpenFileState {
    status_flags: AtomicU32,
    lock_owner: super::file_lock::LockOwner,
    range_locks: super::range_lock::RangeLocks,
}

pub struct VfsFileObject {
    /// Advisory locks belong to the open description, so dup/fork share them.
    /// Drop this before the backing file can release/reuse its inode identity.
    state: Arc<OpenFileState>,
    /// The underlying FileObject from the filesystem implementation
    inner: Arc<dyn FileObject>,
    /// The VfsEntry this FileObject was created from (for *at syscalls)
    vfs_entry: Arc<VfsEntry>,
    /// The mount point containing this VfsEntry
    mount_point: Arc<MountPoint>,
    /// The original path used to open this file (for debugging/logging)
    original_path: String,
    grant: FileGrant,
}

impl VfsFileObject {
    /// Create a new VfsFileObject
    pub(crate) fn new(
        inner: Arc<dyn FileObject>,
        vfs_entry: Arc<VfsEntry>,
        mount_point: Arc<MountPoint>,
        original_path: String,
        flags: u32,
        grant: FileGrant,
    ) -> Self {
        Self {
            inner,
            vfs_entry,
            mount_point,
            original_path,
            grant,
            state: Arc::new(OpenFileState {
                status_flags: AtomicU32::new(flags & scarlet_abi::fs::VFS_O_APPEND),
                lock_owner: super::file_lock::LockOwner::new(),
                range_locks: super::range_lock::RangeLocks::new(),
            }),
        }
    }

    pub(crate) fn grant(&self) -> FileGrant {
        self.grant
    }

    pub(crate) fn with_grant(&self, grant: FileGrant) -> Self {
        Self {
            grant: self.grant.intersect(grant),
            state: self.state.clone(),
            inner: self.inner.clone(),
            vfs_entry: self.vfs_entry.clone(),
            mount_point: self.mount_point.clone(),
            original_path: self.original_path.clone(),
        }
    }

    pub(crate) fn readable(&self) -> bool {
        self.grant.permits(crate::shield::access::READ)
    }

    pub(crate) fn writable(&self) -> bool {
        self.grant.permits(crate::shield::access::WRITE)
    }

    pub fn status_flags(&self) -> u32 {
        self.state.status_flags.load(Ordering::Acquire)
    }

    pub(crate) fn lock_owner(&self) -> &super::file_lock::LockOwner {
        &self.state.lock_owner
    }

    pub(crate) fn range_locks(&self) -> &super::range_lock::RangeLocks {
        &self.state.range_locks
    }

    pub fn set_append(&self, append: bool) {
        self.state.status_flags.store(
            if append {
                scarlet_abi::fs::VFS_O_APPEND
            } else {
                0
            },
            Ordering::Release,
        );
    }

    /// Get the VfsEntry this FileObject was created from
    pub fn get_vfs_entry(&self) -> &Arc<VfsEntry> {
        &self.vfs_entry
    }

    /// Get the mount point containing this VfsEntry
    pub fn get_mount_point(&self) -> &Arc<MountPoint> {
        &self.mount_point
    }

    /// Get the original path used to open this file
    pub fn get_original_path(&self) -> &str {
        &self.original_path
    }

    /// Get the filesystem-specific file object wrapped by this VFS object.
    ///
    /// # Returns
    ///
    /// Shared reference to the inner file object.
    pub fn inner(&self) -> &Arc<dyn FileObject> {
        &self.inner
    }

    /// Enable downcasting for VfsFileObject detection
    pub fn as_any(&self) -> &dyn Any {
        self
    }
}

impl StreamOps for VfsFileObject {
    fn write_empty(&self) -> Result<usize, StreamError> {
        if !self.writable() {
            return Err(StreamError::PermissionDenied);
        }
        self.inner.write_empty()
    }

    fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        if !self.readable() {
            return Err(StreamError::PermissionDenied);
        }
        self.inner.read(buffer)
    }

    fn write(&self, buffer: &[u8]) -> Result<usize, StreamError> {
        if !self.writable() {
            return Err(StreamError::PermissionDenied);
        }
        if self.status_flags() & scarlet_abi::fs::VFS_O_APPEND != 0 {
            self.inner.append(buffer)
        } else {
            self.inner.write(buffer)
        }
    }
}

impl ControlOps for VfsFileObject {
    fn control(&self, command: u32, arg: usize) -> Result<i32, &'static str> {
        self.inner.control(command, arg)
    }
}

impl MemoryMappingOps for VfsFileObject {
    fn prepare_mapping(&self, request: MappingRequest) -> Result<PreparedMapping, MappingError> {
        let ceiling =
            self.maximum_mapping_permissions() & self.grant.mapping_ceiling(request.is_shared);
        if request.permissions & !ceiling != 0 {
            return Err(MappingError::PermissionDenied);
        }
        if !self.readable() {
            return Err(MappingError::Unsupported);
        }
        let mut prepared = self.inner.prepare_mapping(request)?;
        prepared.maximum_permissions &= ceiling;
        #[cfg(feature = "hosted")]
        crate::hosted::file_mapping::prepare(&self.inner, request, &mut prepared)?;
        Ok(prepared)
    }

    fn mapping_owner_for_range(
        &self,
        offset: usize,
        length: usize,
    ) -> Option<Arc<dyn MemoryMappingOps>> {
        self.inner.mapping_owner_for_range(offset, length)
    }
    fn new_mapping_permissions(&self, is_shared: bool) -> usize {
        self.inner.new_mapping_permissions(is_shared)
            & self.maximum_mapping_permissions()
            & self.grant.mapping_ceiling(is_shared)
    }

    fn maximum_mapping_permissions(&self) -> usize {
        self.inner.maximum_mapping_permissions()
            & if self.mount_point.restrictions.allows_execution() {
                usize::MAX
            } else {
                !(crate::vm::vmem::VirtualMemoryPermission::Execute as usize)
            }
    }

    fn get_mapping_info(
        &self,
        offset: usize,
        length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        self.inner.get_mapping_info(offset, length)
    }

    fn get_mapping_info_with(
        &self,
        offset: usize,
        length: usize,
        is_shared: bool,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        self.inner.get_mapping_info_with(offset, length, is_shared)
    }

    fn on_mapped(&self, vaddr: usize, paddr: u64, length: usize, offset: usize) {
        self.inner.on_mapped(vaddr, paddr, length, offset);
    }

    fn on_mapping_inherited(&self, vaddr: usize, paddr: u64, length: usize, vm_start: usize) {
        self.inner
            .on_mapping_inherited(vaddr, paddr, length, vm_start);
    }

    fn on_unmapped(&self, vaddr: usize, length: usize) {
        self.inner.on_unmapped(vaddr, length);
    }

    fn resident_pages(&self, vm_start: usize, vaddr: usize, count: usize) -> Vec<Option<u64>> {
        self.inner.resident_pages(vm_start, vaddr, count)
    }

    fn private_fault_requires_copy(
        &self,
        access: &crate::object::capability::memory_mapping::AccessKind,
    ) -> bool {
        self.inner.private_fault_requires_copy(access)
    }

    fn fault_page_permissions(
        &self,
        access: &crate::object::capability::memory_mapping::AccessKind,
        default_permissions: usize,
    ) -> usize {
        self.inner
            .fault_page_permissions(access, default_permissions)
    }

    fn supports_mmap(&self) -> bool {
        self.readable() && self.inner.supports_mmap()
    }

    fn mmap_owner_name(&self) -> alloc::string::String {
        alloc::format!("vfs:{}", self.get_original_path())
    }

    fn resolve_fault(
        &self,
        access: &crate::object::capability::memory_mapping::AccessKind,
        page_idx: usize,
        vm_start: usize,
    ) -> core::result::Result<
        crate::object::capability::memory_mapping::ResolveFaultResult,
        crate::object::capability::memory_mapping::ResolveFaultError,
    > {
        self.inner.resolve_fault(access, page_idx, vm_start)
    }
}

impl FileObject for VfsFileObject {
    fn allows_execution(&self) -> bool {
        self.mount_point.restrictions.allows_execution() && self.inner.allows_execution()
    }
    fn check_image_execution(&self) -> Result<(), &'static str> {
        if !self.mount_point.restrictions.allows_execution() {
            return Err("execution disabled on mount");
        }
        self.inner.check_image_execution()?;
        crate::shield::access::check(
            self.vfs_entry.node().as_ref(),
            crate::shield::access::EXECUTE,
        )
        .map_err(|_| "inode execution denied")
    }
    fn allows_execution_privilege_gain(&self) -> bool {
        self.mount_point.restrictions.allows_privilege_gain()
            && self.inner.allows_execution_privilege_gain()
    }

    fn supports_append(&self) -> bool {
        self.inner.supports_append()
    }

    fn append(&self, buffer: &[u8]) -> Result<usize, StreamError> {
        if !self.writable() {
            return Err(StreamError::PermissionDenied);
        }
        self.inner.append(buffer)
    }

    fn seek_signed(&self, offset: i64, whence: u32) -> Result<u64, StreamError> {
        self.inner.seek_signed(offset, whence)
    }

    fn set_times(&self, times: crate::fs::FileTimeUpdate) -> Result<(), StreamError> {
        self.mount_point
            .check_writable()
            .map_err(StreamError::from)?;
        self.vfs_entry
            .node()
            .set_times(times)
            .map_err(StreamError::from)
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, StreamError> {
        if !self.readable() {
            return Err(StreamError::PermissionDenied);
        }
        self.inner.read_at(offset, buffer)
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> Result<usize, StreamError> {
        if !self.writable() {
            return Err(StreamError::PermissionDenied);
        }
        self.inner.write_at(offset, buffer)
    }

    fn seek(&self, whence: SeekFrom) -> Result<u64, StreamError> {
        self.inner.seek(whence)
    }

    fn metadata(&self) -> Result<FileMetadata, StreamError> {
        let mut metadata = self.inner.metadata()?;
        // Filesystems such as overlay expose their own inode identity while
        // delegating I/O to a file from another backing filesystem.
        metadata.file_id = self.vfs_entry.node().id();
        Ok(metadata)
    }

    fn truncate(&self, size: u64) -> Result<(), StreamError> {
        if !self.writable() {
            return Err(StreamError::PermissionDenied);
        }
        self.inner.truncate(size)
    }

    fn sync(&self) -> Result<(), StreamError> {
        self.inner.sync()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Selectable for VfsFileObject {
    fn acknowledge_ready(&self, ready: ReadySet) {
        self.inner.acknowledge_ready(ready);
    }
    fn subscribe_readiness(
        &self,
        interest: ReadyInterest,
        waiter: &alloc::sync::Arc<crate::sync::Waker>,
    ) -> Option<alloc::vec::Vec<crate::sync::readiness::ReadinessRegistration>> {
        self.inner.subscribe_readiness(interest, waiter)
    }
    fn is_hung_up(&self) -> bool {
        self.inner.is_hung_up()
    }

    fn current_ready(&self, interest: ReadyInterest) -> ReadySet {
        self.inner.current_ready(interest)
    }

    fn wait_until_ready(
        &self,
        interest: ReadyInterest,
        trapframe: &mut crate::arch::Trapframe,
        timeout_ticks: Option<u64>,
        min_wait_ticks: u64,
    ) -> SelectWaitOutcome {
        self.inner
            .wait_until_ready(interest, trapframe, timeout_ticks, min_wait_ticks)
    }

    fn set_nonblocking(&self, enabled: bool) {
        self.inner.set_nonblocking(enabled)
    }

    fn is_nonblocking(&self) -> bool {
        self.inner.is_nonblocking()
    }
}
