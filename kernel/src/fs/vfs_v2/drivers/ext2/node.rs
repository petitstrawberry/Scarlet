//! ext2 VFS Node Implementation
//!
//! This module implements the VFS node interface for ext2 filesystem nodes,
//! providing file and directory objects that integrate with the VFS v2 architecture.

use crate::sync::{IrqRwSpinLock, IrqSpinLock};
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    format,
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{any::Any, fmt::Debug};

use crate::object::capability::selectable::{
    ReadyInterest, ReadySet, SelectWaitOutcome, Selectable,
};
use crate::{
    DeviceManager,
    environment::PAGE_SIZE,
    fs::{
        DeviceFileInfo, FileMetadata, FileObject, FilePermission, FileSystemError,
        FileSystemErrorKind, FileType, SeekFrom, SocketFileInfo, vfs_v2::cache::PageCacheCapable,
    },
    mem::{
        page::ContiguousPages,
        page_cache::{PageCacheManager, PageIndex},
    },
    object::capability::{ControlOps, MemoryMappingOps, StreamError, StreamOps},
    vm::addr::phys_to_virt,
};

use super::{
    Ext2FileSystem,
    structures::{EXT2_S_IFDIR, EXT2_S_IFMT, EXT2_S_IFREG},
};
use crate::fs::vfs_v2::core::{FileSystemOperations, VfsNode};

/// ext2 VFS Node
///
/// Represents a file or directory in the ext2 filesystem. This node
/// implements the VfsNode trait and provides access to ext2-specific
/// file operations.
#[derive(Debug)]
pub struct Ext2Node {
    /// Inode number in the ext2 filesystem
    inode_number: u32,
    /// File type (directory, regular file, etc.)
    file_type: FileType,
    /// Unique file ID for VFS
    file_id: u64,
    /// Weak reference to the filesystem
    filesystem: IrqRwSpinLock<Option<Weak<dyn FileSystemOperations>>>,
    inode_guard: IrqSpinLock<Option<super::Ext2OpenGuard>>,
}

impl Ext2Node {
    /// Create a new ext2 node
    pub fn new(inode_number: u32, file_type: FileType, file_id: u64) -> Self {
        Self {
            inode_number,
            file_type,
            file_id,
            filesystem: IrqRwSpinLock::new(None),
            inode_guard: IrqSpinLock::new(None),
        }
    }

    /// Get the inode number
    pub fn inode_number(&self) -> u32 {
        self.inode_number
    }

    /// Set the filesystem reference
    pub fn set_filesystem(&self, fs: Weak<dyn FileSystemOperations>) {
        if let Some(filesystem) = fs.upgrade() {
            if let Some(ext2) = filesystem.as_any().downcast_ref::<Ext2FileSystem>() {
                let mut guard = self.inode_guard.lock();
                if guard.is_none() {
                    *guard = Some(ext2.pin_open_inode(self.inode_number));
                }
            }
        }
        *self.filesystem.write() = Some(fs);
    }

    /// Get the filesystem reference
    pub fn filesystem(&self) -> Option<Weak<dyn FileSystemOperations>> {
        self.filesystem.read().clone()
    }

    /// Internal EA access deliberately skips the public reserved-name policy.
    /// Callers must supply a key produced by the xattr metadata API.
    pub(super) fn raw_get_xattr(
        &self,
        name: &[u8],
    ) -> Result<Vec<u8>, crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        let filesystem = self
            .filesystem()
            .and_then(|weak| weak.upgrade())
            .ok_or(Error::Unsupported)?;
        let fs = filesystem
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(Error::Unsupported)?;
        fs.get_ext2_xattr(self.inode_number, name)
    }

    pub(super) fn raw_set_xattr(
        &self,
        name: &[u8],
        value: &[u8],
        mode: crate::fs::vfs_v2::xattr::SetMode,
    ) -> Result<(), crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        let filesystem = self
            .filesystem()
            .and_then(|weak| weak.upgrade())
            .ok_or(Error::Unsupported)?;
        let fs = filesystem
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(Error::Unsupported)?;
        fs.set_ext2_xattr(self.inode_number, name, value, mode)
    }

    pub(super) fn raw_remove_xattr(
        &self,
        name: &[u8],
    ) -> Result<(), crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        let filesystem = self
            .filesystem()
            .and_then(|weak| weak.upgrade())
            .ok_or(Error::Unsupported)?;
        let fs = filesystem
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(Error::Unsupported)?;
        fs.remove_ext2_xattr(self.inode_number, name)
    }

    fn label_metadata_error(
        error: crate::fs::vfs_v2::xattr::Error,
        operation: &str,
    ) -> FileSystemError {
        use crate::fs::vfs_v2::xattr::Error;
        let kind = match error {
            Error::PermissionDenied => FileSystemErrorKind::PermissionDenied,
            Error::NoSpace => FileSystemErrorKind::NoSpace,
            Error::TooLarge => FileSystemErrorKind::ValueOverflow,
            Error::Io | Error::Unsupported | Error::InvalidName => FileSystemErrorKind::IoError,
            Error::Missing | Error::Exists => FileSystemErrorKind::InvalidData,
        };
        FileSystemError::new(
            kind,
            format!(
                "Failed to {} native ext2 label metadata: {:?}",
                operation, error
            ),
        )
    }
}

impl VfsNode for Ext2Node {
    fn inode_security(
        &self,
    ) -> Result<Option<crate::shield::access::InodeSecurity>, FileSystemError> {
        use crate::shield::access::InodeSecurity;
        let filesystem = self.filesystem().and_then(|w| w.upgrade()).ok_or_else(|| {
            FileSystemError::new(FileSystemErrorKind::IoError, "Lost ext2 filesystem")
        })?;
        let fs = filesystem
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::IoError, "Invalid ext2 filesystem")
            })?;
        let lock = fs.get_inode_lock(self.inode_number);
        let _guard = lock.lock();
        let (generation, cached) = fs.cached_access_acl(self.inode_number);
        let inode = fs.read_inode(self.inode_number)?;
        let acl = if inode.get_file_acl() == 0 && fs.superblock.get_inode_size() == 128 {
            None
        } else if let Some(acl) = cached {
            acl
        } else {
            fs.load_access_acl(generation, self.inode_number, &inode)
                .map_err(|e| Self::label_metadata_error(e, "read access ACL"))?
        };
        Ok(Some(InodeSecurity {
            access: fs.inode_access(&inode),
            directory: inode.get_mode() & EXT2_S_IFMT == EXT2_S_IFDIR,
            acl,
        }))
    }
    fn get_xattr(&self, name: &[u8]) -> Result<Vec<u8>, crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr;
        xattr::validate_name(name)?;
        self.raw_get_xattr(name)
    }

    fn set_xattr(
        &self,
        name: &[u8],
        value: &[u8],
        mode: crate::fs::vfs_v2::xattr::SetMode,
    ) -> Result<(), crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr;
        if name == scarlet_abi::shield::FILE_ACCESS_ACL {
            crate::shield::access::check_domain(self, scarlet_abi::shield::VFS_CHANGE_ATTRIBUTES)
                .map_err(|_| xattr::Error::PermissionDenied)?;
        }
        xattr::validate_name(name)?;
        if value.len() > xattr::MAX_VALUE {
            return Err(xattr::Error::TooLarge);
        }
        self.raw_set_xattr(name, value, mode)
    }

    fn list_xattrs(&self) -> Result<Vec<Vec<u8>>, crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr;
        let filesystem = self
            .filesystem()
            .and_then(|weak| weak.upgrade())
            .ok_or(xattr::Error::Unsupported)?;
        let fs = filesystem
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(xattr::Error::Unsupported)?;
        let mut names = fs.list_ext2_xattrs(self.inode_number)?;
        names.retain(|name| xattr::validate_name(name).is_ok());
        Ok(names)
    }

    fn remove_xattr(&self, name: &[u8]) -> Result<(), crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr;
        if name == scarlet_abi::shield::FILE_ACCESS_ACL {
            crate::shield::access::check_domain(self, scarlet_abi::shield::VFS_CHANGE_ATTRIBUTES)
                .map_err(|_| xattr::Error::PermissionDenied)?;
        }
        xattr::validate_name(name)?;
        self.raw_remove_xattr(name)
    }

    fn read_label_metadata(&self, domain: &[u8; 16]) -> Result<Option<Vec<u8>>, FileSystemError> {
        use crate::fs::vfs_v2::xattr;
        let key = xattr::label_metadata_key(domain);
        match self.raw_get_xattr(&key) {
            Ok(value) if value.len() <= 512 => Ok(Some(value)),
            Ok(_) => Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Native label metadata exceeds 512 bytes",
            )),
            Err(xattr::Error::Missing) => Ok(None),
            Err(error) => Err(Self::label_metadata_error(error, "read")),
        }
    }

    fn write_label_metadata(&self, domain: &[u8; 16], value: &[u8]) -> Result<(), FileSystemError> {
        use crate::fs::vfs_v2::xattr;
        if value.len() > 512 {
            return Err(FileSystemError::new(
                FileSystemErrorKind::ValueOverflow,
                "Native label metadata exceeds 512 bytes",
            ));
        }
        let key = xattr::label_metadata_key(domain);
        self.raw_set_xattr(&key, value, xattr::SetMode::Upsert)
            .map_err(|error| Self::label_metadata_error(error, "write"))
    }

    fn owner_identity(&self) -> Option<crate::shield::identity::ActiveIdentity> {
        let filesystem = self.filesystem()?.upgrade()?;
        let fs = filesystem.as_any().downcast_ref::<Ext2FileSystem>()?;
        Some(
            fs.inode_access(&fs.read_inode(self.inode_number).ok()?)
                .owner,
        )
    }
    fn set_mode(&self, mode: u32) -> Result<(), FileSystemError> {
        crate::shield::access::check_domain(self, scarlet_abi::shield::VFS_CHANGE_ATTRIBUTES)?;
        let filesystem = self
            .filesystem()
            .and_then(|weak| weak.upgrade())
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::IoError, "Resource filesystem gone")
            })?;
        filesystem
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::NotSupported, "Invalid filesystem")
            })?
            .set_inode_mode(self.inode_number, mode)
    }
    fn set_owner_identity(
        &self,
        principal: Option<crate::shield::identity::Principal>,
        group: Option<crate::shield::identity::Group>,
    ) -> Result<(), FileSystemError> {
        crate::shield::access::check_domain(self, scarlet_abi::shield::VFS_CHANGE_ATTRIBUTES)?;
        let filesystem = self
            .filesystem()
            .and_then(|weak| weak.upgrade())
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::IoError, "Resource filesystem gone")
            })?;
        filesystem
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::NotSupported, "Ownership unavailable")
            })?
            .set_inode_owner(self.inode_number, principal, group)
    }

    fn shield_labels(&self) -> Option<Arc<crate::shield::file::Labels>> {
        let filesystem = self.filesystem()?.upgrade()?;
        Some(
            filesystem
                .as_any()
                .downcast_ref::<Ext2FileSystem>()?
                .labels_for_inode(self.inode_number),
        )
    }

    fn set_times(&self, times: crate::fs::FileTimeUpdate) -> Result<(), FileSystemError> {
        let filesystem = self
            .filesystem()
            .and_then(|weak| weak.upgrade())
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::NotSupported, "Filesystem unavailable")
            })?;
        let ext2 = filesystem
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::NotSupported, "Invalid filesystem")
            })?;
        ext2.set_inode_times(self.inode_number, times)
    }

    fn id(&self) -> u64 {
        self.file_id
    }

    fn filesystem(&self) -> Option<Weak<dyn FileSystemOperations>> {
        self.filesystem.read().clone()
    }

    fn file_type(&self) -> Result<FileType, FileSystemError> {
        Ok(self.file_type.clone())
    }

    fn metadata(&self) -> Result<FileMetadata, FileSystemError> {
        crate::profile_scope!("ext2::node::metadata");

        // Read the actual inode to get real metadata
        let filesystem = self
            .filesystem()
            .and_then(|weak_fs| weak_fs.upgrade())
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Filesystem not available",
                )
            })?;

        let ext2_fs = filesystem
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::NotSupported, "Invalid filesystem type")
            })?;

        let inode = ext2_fs.read_inode(self.inode_number)?;

        let permissions = FilePermission::Inode(ext2_fs.inode_access(&inode));

        let cache_id =
            crate::fs::vfs_v2::cache::CacheId::new((ext2_fs.fs_id().get() << 32) | self.file_id);
        let size = match PageCacheManager::global().cached_object_size(cache_id) {
            Some(size) => size,
            None => inode.get_size_in_memory()?,
        };
        let modified_time = PageCacheManager::global().cached_object_modified_time(cache_id);
        let changed_time = PageCacheManager::global().cached_object_changed_time(cache_id);

        Ok(FileMetadata {
            file_type: self.file_type.clone(),
            size,
            permissions,
            created_time: changed_time.unwrap_or(inode.get_ctime() as u64),
            modified_time: modified_time.unwrap_or(inode.get_mtime() as u64),
            accessed_time: inode.get_atime() as u64,
            file_id: self.file_id,
            link_count: inode.get_links_count() as u32,
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn read_link(&self) -> Result<String, FileSystemError> {
        // Check if this is actually a symbolic link
        if !matches!(self.file_type, FileType::SymbolicLink(_)) {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Not a symbolic link",
            ));
        }

        // Get filesystem reference
        let filesystem = self
            .filesystem()
            .and_then(|weak_fs| weak_fs.upgrade())
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Filesystem not available",
                )
            })?;

        let ext2_fs = filesystem
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::NotSupported, "Invalid filesystem type")
            })?;

        // Read the inode and use the new read_symlink_target method
        let inode = ext2_fs.read_inode(self.inode_number)?;
        inode.read_symlink_target(ext2_fs)
    }
}

/// A file offset or length beyond what this kernel can address.
fn file_too_large() -> StreamError {
    StreamError::from(FileSystemError::new(
        FileSystemErrorKind::ValueOverflow,
        "ext2 file exceeds the address size",
    ))
}

/// ext2 File Object
///
/// Handles file operations for regular files in the ext2 filesystem.
#[derive(Debug)]
pub struct Ext2FileObject {
    /// Released after the Drop writeback finishes; prevents live inode reuse.
    open_guard: Option<super::Ext2OpenGuard>,
    /// Inode number of the file
    inode_number: u32,
    /// File ID
    file_id: u64,
    /// Current position in the file
    position: IrqSpinLock<u64>,
    /// Optional logical size override after in-memory writes (not yet flushed)
    size_override: IrqSpinLock<Option<usize>>,
    /// Dirty flag indicating in-memory changes not yet persisted to disk
    dirty: IrqSpinLock<bool>,
    /// Weak reference to the filesystem
    filesystem: IrqRwSpinLock<Option<Weak<dyn FileSystemOperations>>>,
    /// Page-aligned backing for mmap operations (lazy initialized)
    mmap_backing: IrqRwSpinLock<Option<ContiguousPages>>,
    /// Byte length of the mmap backing (file size snapshot)
    mmap_backing_len: IrqSpinLock<usize>,
    /// Active mmap ranges keyed by starting virtual address
    mmap_ranges: IrqRwSpinLock<BTreeMap<usize, MmapRange>>,
    /// Mappings made of this file: each keeps its page cache from reclaim,
    /// which cannot see the page tables, until the file object goes, which no
    /// mapping outlives.
    mappings: core::sync::atomic::AtomicUsize,
}

impl Ext2FileObject {
    pub(super) fn with_open_guard(
        inode_number: u32,
        file_id: u64,
        guard: super::Ext2OpenGuard,
    ) -> Self {
        let mut object = Self::new(inode_number, file_id);
        object.open_guard = Some(guard);
        object
    }

    /// Create a new ext2 file object
    pub fn new(inode_number: u32, file_id: u64) -> Self {
        Self {
            open_guard: None,
            inode_number,
            file_id,
            position: IrqSpinLock::new(0),
            size_override: IrqSpinLock::new(None),
            dirty: IrqSpinLock::new(false),
            filesystem: IrqRwSpinLock::new(None),
            mmap_backing: IrqRwSpinLock::new(None),
            mmap_backing_len: IrqSpinLock::new(0),
            mmap_ranges: IrqRwSpinLock::new(BTreeMap::new()),
            mappings: core::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Set the filesystem reference
    pub fn set_filesystem(&self, fs: Weak<dyn FileSystemOperations>) {
        *self.filesystem.write() = Some(fs);
    }

    /// Get the file ID
    pub fn file_id(&self) -> u64 {
        self.file_id
    }

    /// Flush current page-cache-backed content to disk.
    fn sync_to_disk(&self) -> Result<(), StreamError> {
        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or(StreamError::Closed)?;
        let ext2_fs = fs
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(StreamError::NotSupported)?;
        let inode_lock = ext2_fs.get_inode_lock(self.inode_number);
        let _inode_guard = crate::object::capability::file::lock_file_operation(&inode_lock)?;
        let no_size_override = self.size_override.lock().is_none();
        let is_dirty = *self.dirty.lock();
        let cache_id = self.cache_id();
        // fsync applies to the inode, including writes through another open
        // handle. Per-handle flags alone cannot describe the shared cache.
        if no_size_override && !is_dirty && !PageCacheManager::global().has_dirty_pages(cache_id) {
            return Ok(());
        }

        let on_disk = ext2_fs
            .read_inode(self.inode_number)
            .map_err(|e| {
                crate::println!(
                    "[ext2] sync_to_disk: read_inode failed for inode {}: {:?}",
                    self.inode_number,
                    e
                );
                StreamError::IoError
            })?
            .get_size_in_memory()
            .map_err(StreamError::from)?;
        let eff_size = PageCacheManager::global()
            .cached_object_size(cache_id)
            .unwrap_or_else(|| self.effective_size(on_disk));
        PageCacheManager::global()
            .flush_batch(cache_id, |pages| {
                ext2_fs
                    .write_cached_pages_locked(self.inode_number, eff_size, pages)
                    .map_err(|_| "ext2 page writeback failed")
            })
            .map_err(|e| {
                crate::println!(
                    "[ext2] sync_to_disk: page writeback failed for inode {} (size {}): {:?}",
                    self.inode_number,
                    eff_size,
                    e
                );
                StreamError::IoError
            })?;

        if !PageCacheManager::global().has_dirty_pages(cache_id) {
            *self.size_override.lock() = None;
            *self.dirty.lock() = false;
        }
        Ok(())
    }

    fn effective_size(&self, inode_size: usize) -> usize {
        if let Some(size) = PageCacheManager::global().cached_object_size(self.cache_id()) {
            return size;
        }
        let mut file_size = inode_size;
        if let Some(override_size) = *self.size_override.lock() {
            if override_size > file_size {
                file_size = override_size;
            }
        }
        file_size
    }

    /// Caller holds this inode's lock until size and cursor publication finish.
    fn write_at_locked(
        &self,
        ext2_fs: &Ext2FileSystem,
        off: usize,
        buffer: &[u8],
    ) -> Result<usize, StreamError> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let new_end = off.checked_add(buffer.len()).ok_or_else(file_too_large)?;
        ext2_fs
            .check_file_size(new_end as u64)
            .map_err(StreamError::from)?;
        let stored_size = self.metadata()?.size;
        let first_page = (off / PAGE_SIZE) as PageIndex;
        let last_page = ((new_end - 1) / PAGE_SIZE) as PageIndex;
        let count = usize::try_from(last_page - first_page + 1)
            .map_err(|_| StreamError::InvalidArgument)?;
        // A page-load failure must not hide a partial write. Resolve all pages
        // before changing their data or publishing the new EOF.
        let pages = ext2_fs.pin_file_pages(self.inode_number, first_page, count)?;
        let mut written = 0;
        for page in &pages {
            let page_offset = (off + written) % PAGE_SIZE;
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
        drop(pages);
        #[cfg(test)]
        ext2_fs.observe_pending_write(self.inode_number, new_end);
        let mut size_override = self.size_override.lock();
        *size_override = Some(size_override.unwrap_or(0).max(new_end));
        drop(size_override);
        PageCacheManager::global().record_object_write(
            self.cache_id(),
            new_end,
            stored_size,
            super::current_timestamp().map(u64::from),
        );
        *self.dirty.lock() = true;
        Ok(written)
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

        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or(StreamError::Closed)?;
        let ext2_fs = fs
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(StreamError::NotSupported)?;

        let cache_id = self.cache_id();
        let backing_ptr = backing.as_ptr() as *mut u8;
        for page_index in 0..num_pages {
            let pinned = PageCacheManager::global()
                .pin_or_load(cache_id, page_index as u64, |paddr| {
                    ext2_fs
                        .read_page_content(self.inode_number, page_index as u64, paddr)
                        .map_err(|_| "ext2: read_page_content failed")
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
}

#[derive(Clone, Copy, Debug)]
struct MmapRange {
    vaddr_start: usize,
    vaddr_end: usize,
    offset: usize,
}

impl StreamOps for Ext2FileObject {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        crate::profile_scope!("ext2::node::read");

        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or(StreamError::Closed)?;
        let ext2_fs = fs
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(StreamError::NotSupported)?;

        // Append publishes EOF and this handle's cursor together while holding
        // the inode lock. Reads must not observe the intervening state.
        let inode_lock = ext2_fs.get_inode_lock(self.inode_number);
        let _inode_guard = crate::object::capability::file::lock_file_operation(&inode_lock)?;
        let inode = ext2_fs
            .read_inode(self.inode_number)
            .map_err(|_| StreamError::IoError)?;
        let file_size = self.effective_size(inode.get_size_in_memory().map_err(StreamError::from)?);

        if buffer.is_empty() {
            return Ok(0);
        }

        loop {
            // Snapshot the shared file position without retaining an IRQ-off
            // guard across page-cache or block-device I/O.
            let current_pos =
                usize::try_from(*self.position.lock()).map_err(|_| StreamError::InvalidArgument)?;
            if current_pos >= file_size {
                return Ok(0);
            }

            let bytes_to_read = core::cmp::min(buffer.len(), file_size - current_pos);
            let end_pos = current_pos
                .checked_add(bytes_to_read)
                .ok_or(StreamError::InvalidArgument)?;
            let first_page = (current_pos / PAGE_SIZE) as PageIndex;
            let last_page = ((end_pos - 1) / PAGE_SIZE) as PageIndex;
            let page_count = usize::try_from(last_page - first_page + 1)
                .map_err(|_| StreamError::InvalidArgument)?;
            let pinned_pages = ext2_fs.pin_file_pages(self.inode_number, first_page, page_count)?;

            // Reserve exactly the range whose pages were loaded. If another
            // thread advanced this shared file description meanwhile, discard
            // these pins and retry from the new position.
            let reserved = {
                let mut position = self.position.lock();
                if usize::try_from(*position).ok() != Some(current_pos) {
                    false
                } else {
                    *position = u64::try_from(end_pos).map_err(|_| StreamError::InvalidArgument)?;
                    true
                }
            };
            if !reserved {
                continue;
            }

            let mut copied = 0usize;
            let mut pos = current_pos;
            while copied < bytes_to_read {
                let page_index = (pos / PAGE_SIZE) as PageIndex;
                let page_offset = pos % PAGE_SIZE;
                let bytes_in_page = core::cmp::min(bytes_to_read - copied, PAGE_SIZE - page_offset);
                let pinned = &pinned_pages[(page_index - first_page) as usize];

                unsafe {
                    let src = (phys_to_virt(pinned.paddr()) as *const u8).add(page_offset);
                    let dst = buffer.as_mut_ptr().add(copied);
                    core::ptr::copy_nonoverlapping(src, dst, bytes_in_page);
                }

                copied += bytes_in_page;
                pos += bytes_in_page;
            }

            return Ok(bytes_to_read);
        }
    }

    fn write(&self, buffer: &[u8]) -> Result<usize, StreamError> {
        crate::profile_scope!("ext2::node::write");

        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or(StreamError::Closed)?;
        let ext2_fs = fs
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(StreamError::NotSupported)?;

        let bytes_to_write = buffer.len();
        if bytes_to_write == 0 {
            return Ok(0);
        }

        let inode_lock = ext2_fs.get_inode_lock(self.inode_number);
        let _inode_guard = crate::object::capability::file::lock_file_operation(&inode_lock)?;
        let cache_id = self.cache_id();
        let end_pos = loop {
            let current_pos =
                usize::try_from(*self.position.lock()).map_err(|_| StreamError::InvalidArgument)?;
            let end_pos = current_pos
                .checked_add(bytes_to_write)
                .ok_or_else(file_too_large)?;
            ext2_fs
                .check_file_size(end_pos as u64)
                .map_err(StreamError::from)?;
            let first_page = (current_pos / PAGE_SIZE) as PageIndex;
            let last_page = ((end_pos - 1) / PAGE_SIZE) as PageIndex;
            let page_count = usize::try_from(last_page - first_page + 1)
                .map_err(|_| StreamError::InvalidArgument)?;
            let mut pinned_pages = Vec::with_capacity(page_count);

            for page_index in first_page..=last_page {
                let pinned = PageCacheManager::global()
                    .pin_or_load(cache_id, page_index, |paddr| {
                        ext2_fs
                            .read_page_content(self.inode_number, page_index, paddr)
                            .map_err(|_| "Failed to load page")
                    })
                    .map_err(|_| StreamError::IoError)?;
                pinned_pages.push(pinned);
            }

            let reserved = {
                let mut position = self.position.lock();
                if usize::try_from(*position).ok() != Some(current_pos) {
                    false
                } else {
                    *position = u64::try_from(end_pos).map_err(|_| StreamError::InvalidArgument)?;
                    true
                }
            };
            if !reserved {
                continue;
            }

            let mut written = 0usize;
            let mut pos = current_pos;
            while written < bytes_to_write {
                let page_index = (pos / PAGE_SIZE) as PageIndex;
                let page_offset = pos % PAGE_SIZE;
                let chunk = core::cmp::min(bytes_to_write - written, PAGE_SIZE - page_offset);
                let pinned = &pinned_pages[(page_index - first_page) as usize];

                unsafe {
                    let dst = (phys_to_virt(pinned.paddr()) as *mut u8).add(page_offset);
                    let src = buffer.as_ptr().add(written);
                    core::ptr::copy_nonoverlapping(src, dst, chunk);
                }

                pinned.mark_dirty();
                written += chunk;
                pos += chunk;
            }
            *self.dirty.lock() = true;
            break end_pos;
        };

        #[cfg(test)]
        ext2_fs.observe_pending_write(self.inode_number, end_pos);
        let mut override_size = self.size_override.lock();
        let new_end = end_pos;
        match *override_size {
            Some(cur) => {
                if new_end > cur {
                    *override_size = Some(new_end);
                }
            }
            None => {
                let base = ext2_fs
                    .read_inode(self.inode_number)
                    .map_err(|_| StreamError::IoError)?
                    .get_size_in_memory()
                    .map_err(StreamError::from)?;
                if new_end > base {
                    *override_size = Some(new_end);
                }
            }
        }
        drop(override_size);

        let inode_size = ext2_fs
            .read_inode(self.inode_number)
            .map_err(|_| StreamError::IoError)?
            .get_size_in_memory()
            .map_err(StreamError::from)?;
        PageCacheManager::global().record_object_write(
            cache_id,
            end_pos,
            inode_size,
            super::current_timestamp().map(u64::from),
        );

        Ok(bytes_to_write)
    }
}

impl ControlOps for Ext2FileObject {}

impl MemoryMappingOps for Ext2FileObject {
    fn resident_pages(&self, vm_start: usize, vaddr: usize, count: usize) -> Vec<Option<u64>> {
        let Some(range) = self.mmap_ranges.read().get(&vm_start).copied() else {
            return Vec::new();
        };
        let last = vaddr.saturating_add(count * PAGE_SIZE - 1);
        if vaddr < range.vaddr_start || last > range.vaddr_end || vaddr % PAGE_SIZE != 0 {
            return Vec::new();
        }
        let file_offset = range.offset + (vaddr - range.vaddr_start);
        if file_offset % PAGE_SIZE != 0 {
            return Vec::new();
        }
        let Some(filesystem) = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
        else {
            return Vec::new();
        };
        let Some(ext2_fs) = filesystem.as_any().downcast_ref::<Ext2FileSystem>() else {
            return Vec::new();
        };
        let Ok(inode) = ext2_fs.read_inode(self.inode_number) else {
            return Vec::new();
        };
        // Only whole pages of file data: resolve_fault zero-fills the last
        // page's tail and pages past the end, which this must not.
        let Ok(inode_size) = inode.get_size_in_memory() else {
            return Vec::new();
        };
        let whole = self.effective_size(inode_size) / PAGE_SIZE;
        let first = file_offset / PAGE_SIZE;
        let mut pages =
            PageCacheManager::global().resident_range(self.cache_id(), first as u64, count);
        for (i, page) in pages.iter_mut().enumerate() {
            if first + i >= whole {
                *page = None;
            }
        }
        pages
    }

    fn get_mapping_info(
        &self,
        offset: usize,
        length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        if offset % PAGE_SIZE != 0 {
            return Err("Offset not page aligned");
        }

        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or("Filesystem closed")?;
        let ext2_fs = fs
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or("Invalid filesystem type")?;
        let inode = ext2_fs
            .read_inode(self.inode_number)
            .map_err(|_| "Read inode failed")?;
        let file_size = self.effective_size(
            inode
                .get_size_in_memory()
                .map_err(|_| "File exceeds the address size")?,
        );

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
            paddr, 0x3, true,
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

            let fs = self
                .filesystem
                .read()
                .as_ref()
                .and_then(|weak| weak.upgrade())
                .ok_or("Filesystem closed")?;
            let ext2_fs = fs
                .as_any()
                .downcast_ref::<Ext2FileSystem>()
                .ok_or("Invalid filesystem type")?;
            let inode = ext2_fs
                .read_inode(self.inode_number)
                .map_err(|_| "Read inode failed")?;
            let file_size = self.effective_size(
                inode
                    .get_size_in_memory()
                    .map_err(|_| "File exceeds the address size")?,
            );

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

    fn on_mapped(&self, _vaddr: usize, _paddr: u64, _length: usize, _offset: usize) {
        if _length == 0 {
            return;
        }
        let vaddr_end = _vaddr.saturating_add(_length - 1);
        let range = MmapRange {
            vaddr_start: _vaddr,
            vaddr_end,
            offset: _offset,
        };
        self.mmap_ranges.write().insert(_vaddr, range);
        PageCacheManager::global().set_object_locked(self.cache_id(), true);
        self.mappings
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }

    /// Reads share the cached page, read-only; only a store copies it.
    fn private_fault_requires_copy(
        &self,
        access: &crate::object::capability::memory_mapping::AccessKind,
    ) -> bool {
        access.op == crate::object::capability::memory_mapping::AccessOp::Store
    }

    fn on_unmapped(&self, vaddr: usize, _length: usize) {
        // A partial munmap can remove the first fragment while later VMAs
        // still reference this original mapping start for file offsets.
        // Retain the range until the open file object itself is dropped.
        let fs = match self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
        {
            Some(fs) => fs,
            None => return,
        };
        let ext2_fs = match fs.as_any().downcast_ref::<Ext2FileSystem>() {
            Some(fs) => fs,
            None => return,
        };

        let inode_lock = ext2_fs.get_inode_lock(self.inode_number);
        let inode_guard = inode_lock.lock();
        // Snapshot the backing before doing sleepable I/O. The backing lock
        // disables interrupts and must not cover inode locking or writeback.
        let data = {
            let backing_guard = self.mmap_backing.read();
            let backing = match backing_guard.as_ref() {
                Some(buf) => buf,
                None => {
                    drop(backing_guard);
                    drop(inode_guard);
                    let _ = self.sync_to_disk();
                    return;
                }
            };
            let backing_len = *self.mmap_backing_len.lock();
            if backing_len == 0 {
                return;
            }
            let backing_ptr = backing.as_ptr() as *const u8;
            unsafe { core::slice::from_raw_parts(backing_ptr, backing_len) }.to_vec()
        };
        let _ = ext2_fs.write_file_content(self.inode_number, &data);
        PageCacheManager::global().invalidate(self.cache_id());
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
        let range = match self.mmap_ranges.read().get(&vm_start).copied() {
            Some(r) => r,
            None => {
                crate::println!(
                    "[ext2] resolve_fault: no mmap_range for vm_start={:#x} vaddr={:#x}",
                    vm_start,
                    access.vaddr
                );
                return Err(crate::object::capability::memory_mapping::ResolveFaultError::Invalid);
            }
        };
        if access.vaddr < range.vaddr_start || access.vaddr > range.vaddr_end {
            crate::println!(
                "[ext2] resolve_fault: vaddr={:#x} outside range={:#x}-{:#x}",
                access.vaddr,
                range.vaddr_start,
                range.vaddr_end
            );
            return Err(crate::object::capability::memory_mapping::ResolveFaultError::Invalid);
        }

        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or(crate::object::capability::memory_mapping::ResolveFaultError::Invalid)?;
        let ext2_fs = fs
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(crate::object::capability::memory_mapping::ResolveFaultError::Invalid)?;
        let inode = ext2_fs
            .read_inode(self.inode_number)
            .map_err(|_| crate::object::capability::memory_mapping::ResolveFaultError::Invalid)?;
        let file_size =
            self.effective_size(inode.get_size_in_memory().map_err(|_| {
                crate::object::capability::memory_mapping::ResolveFaultError::Invalid
            })?);

        let file_offset = range
            .offset
            .saturating_add(access.vaddr.saturating_sub(range.vaddr_start));

        let page_index = (file_offset / PAGE_SIZE) as u64;

        // BSS/zero-fill: pages beyond file content return zeroed pages (POSIX mmap behavior).
        let pinned = if file_size == 0 || file_offset >= file_size {
            PageCacheManager::global()
                .pin_or_load(self.cache_id(), page_index, |paddr| {
                    // SAFETY: paddr is a freshly-allocated page from the page cache.
                    unsafe {
                        core::ptr::write_bytes(phys_to_virt(paddr) as *mut u8, 0, PAGE_SIZE);
                    }
                    Ok(())
                })
                .map_err(|_| {
                    crate::object::capability::memory_mapping::ResolveFaultError::Invalid
                })?
        } else {
            let pinned = PageCacheManager::global()
                .pin_or_load(self.cache_id(), page_index, |paddr| {
                    ext2_fs
                        .read_page_content(self.inode_number, page_index, paddr)
                        .map_err(|_| "ext2: read_page_content failed")
                })
                .map_err(|_| {
                    crate::object::capability::memory_mapping::ResolveFaultError::Invalid
                })?;

            // Zero-fill the tail of the last page if the page extends beyond file_size.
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
            pinned
        };

        if matches!(
            access.op,
            crate::object::capability::memory_mapping::AccessOp::Store
        ) {
            pinned.mark_dirty();
            *self.dirty.lock() = true;
        }

        Ok(
            crate::object::capability::memory_mapping::ResolveFaultResult {
                paddr_page_base: pinned.paddr(),
                is_tail: false,
            },
        )
    }
}

impl FileObject for Ext2FileObject {
    fn metadata(&self) -> Result<FileMetadata, StreamError> {
        // Get filesystem reference
        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or(StreamError::Closed)?;

        // Downcast to Ext2FileSystem
        let ext2_fs = fs
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(StreamError::NotSupported)?;

        // Read inode metadata
        let inode = ext2_fs
            .read_inode(self.inode_number)
            .map_err(|_| StreamError::IoError)?;

        let permissions = FilePermission::Inode(ext2_fs.inode_access(&inode));

        // Determine file type from inode mode
        let file_type = if (inode.mode & EXT2_S_IFMT) == EXT2_S_IFREG {
            FileType::RegularFile
        } else if (inode.mode & EXT2_S_IFMT) == EXT2_S_IFDIR {
            FileType::Directory
        } else {
            FileType::RegularFile // Default fallback
        };

        let inode_size = inode.get_size_in_memory().map_err(StreamError::from)?;
        let size = PageCacheManager::global()
            .cached_object_size(self.cache_id())
            .unwrap_or_else(|| self.effective_size(inode_size));
        let modified_time = PageCacheManager::global().cached_object_modified_time(self.cache_id());
        let changed_time = PageCacheManager::global().cached_object_changed_time(self.cache_id());

        Ok(FileMetadata {
            file_type,
            size,
            permissions,
            created_time: changed_time.unwrap_or(inode.get_ctime() as u64),
            modified_time: modified_time.unwrap_or(inode.get_mtime() as u64),
            accessed_time: inode.atime as u64,
            file_id: self.file_id,
            link_count: inode.links_count as u32,
        })
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, StreamError> {
        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or(StreamError::Closed)?;
        let ext2_fs = fs
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(StreamError::NotSupported)?;
        let inode_size = ext2_fs
            .read_inode(self.inode_number)
            .map_err(|_| StreamError::IoError)?
            .get_size_in_memory()
            .map_err(StreamError::from)?;
        let file_size = self.effective_size(inode_size);
        let off = usize::try_from(offset).map_err(|_| StreamError::InvalidArgument)?;
        if off >= file_size || buffer.is_empty() {
            return Ok(0);
        }
        let bytes = buffer.len().min(file_size - off);
        let first_page = (off / PAGE_SIZE) as PageIndex;
        let count = (off % PAGE_SIZE + bytes).div_ceil(PAGE_SIZE);
        let pinned = ext2_fs.pin_file_pages(self.inode_number, first_page, count)?;
        let mut copied = 0;
        for page in pinned {
            let page_offset = (off + copied) % PAGE_SIZE;
            let len = (PAGE_SIZE - page_offset).min(bytes - copied);
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (phys_to_virt(page.paddr()) as *const u8).add(page_offset),
                    buffer.as_mut_ptr().add(copied),
                    len,
                );
            }
            copied += len;
        }
        Ok(copied)
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> Result<usize, StreamError> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let off = usize::try_from(offset).map_err(|_| file_too_large())?;
        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or(StreamError::Closed)?;
        let ext2_fs = fs
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(StreamError::NotSupported)?;
        let inode_lock = ext2_fs.get_inode_lock(self.inode_number);
        let _inode_guard = crate::object::capability::file::lock_file_operation(&inode_lock)?;
        self.write_at_locked(ext2_fs, off, buffer)
    }

    fn supports_append(&self) -> bool {
        true
    }

    fn append(&self, buffer: &[u8]) -> Result<usize, StreamError> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or(StreamError::Closed)?;
        let ext2_fs = fs
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(StreamError::NotSupported)?;
        let inode_lock = ext2_fs.get_inode_lock(self.inode_number);
        let _inode_guard = crate::object::capability::file::lock_file_operation(&inode_lock)?;
        let off = self.metadata()?.size;
        let written = self.write_at_locked(ext2_fs, off, buffer)?;
        *self.position.lock() = (off + written) as u64;
        Ok(written)
    }

    fn seek_signed(&self, offset: i64, whence: u32) -> Result<u64, StreamError> {
        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or(StreamError::Closed)?;
        let ext2_fs = fs
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(StreamError::NotSupported)?;
        let inode_lock = ext2_fs.get_inode_lock(self.inode_number);
        let _inode_guard = crate::object::capability::file::lock_file_operation(&inode_lock)?;
        // Fetch metadata before disabling preemption with the position lock.
        let eof = if whence == 2 {
            self.metadata()?.size as u64
        } else {
            0
        };
        let mut position = self.position.lock();
        let base = match whence {
            0 => 0,
            1 => *position,
            2 => eof,
            _ => return Err(StreamError::InvalidArgument),
        };
        let next = crate::object::capability::file::checked_seek_position(base, offset)?;
        *position = next;
        Ok(next)
    }

    fn truncate(&self, size: u64) -> Result<(), StreamError> {
        let new_size = usize::try_from(size).map_err(|_| file_too_large())?;
        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or(StreamError::Closed)?;
        let ext2_fs = fs
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(StreamError::NotSupported)?;
        ext2_fs.check_file_size(size).map_err(StreamError::from)?;
        let inode_lock = ext2_fs.get_inode_lock(self.inode_number);
        let _inode_guard = crate::object::capability::file::lock_file_operation(&inode_lock)?;
        let inode_size = ext2_fs
            .read_inode(self.inode_number)
            .map_err(|_| StreamError::IoError)?
            .get_size_in_memory()
            .map_err(StreamError::from)?;
        let cur_size = self.effective_size(inode_size);
        if new_size == cur_size {
            return Ok(());
        }

        // Preserve only dirty retained pages, in bounded pin batches. Clean
        // pages already have disk backing; holes need neither pages nor blocks.
        // Read pins remain live across truncation. Concurrent mmap stores still
        // require mapping-level synchronization, as with ordinary writeback.
        let retained = cur_size.min(new_size);
        PageCacheManager::global()
            .flush_dirty_range(
                self.cache_id(),
                retained.div_ceil(PAGE_SIZE) as u64,
                |pages| {
                    ext2_fs
                        .write_cached_pages_inner(self.inode_number, retained, pages, false)
                        .map_err(|_| "ext2 truncate writeback failed")
                },
            )
            .map_err(|_| StreamError::IoError)?;
        ext2_fs
            .truncate_inode_locked(self.inode_number, cur_size, new_size)
            .map_err(StreamError::from)?;
        // Readers and shared mappings can still hold these physical pages.
        // Keep them alive, but discard cached bytes beyond the successful EOF.
        PageCacheManager::global().zero_cached_tail(self.cache_id(), retained);
        *self.size_override.lock() = None;
        *self.dirty.lock() = false;
        PageCacheManager::global().record_object_size(self.cache_id(), new_size);
        PageCacheManager::global().record_object_write(
            self.cache_id(),
            new_size,
            new_size,
            super::current_timestamp().map(u64::from),
        );

        Ok(())
    }

    fn seek(&self, whence: SeekFrom) -> Result<u64, StreamError> {
        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade());
        // Detached objects historically permit Start/Current cursor changes.
        // Only attached objects can race inode writes/append and need this lock;
        // End still obtains metadata below and fails if no filesystem exists.
        let inode_lock = fs
            .as_ref()
            .and_then(|fs| fs.as_any().downcast_ref::<Ext2FileSystem>())
            .map(|fs| fs.get_inode_lock(self.inode_number));
        let _inode_guard = inode_lock
            .as_ref()
            .map(|lock| crate::object::capability::file::lock_file_operation(lock))
            .transpose()?;
        // Metadata may read an uncached inode from a sleepable block device.
        // Resolve EOF before taking the IRQ-off file-position lock.
        let end_size = if let SeekFrom::End(_) = &whence {
            self.metadata()?.size as u64
        } else {
            0
        };
        let mut pos = self.position.lock();

        match whence {
            SeekFrom::Start(offset) => {
                *pos = offset;
                Ok(*pos)
            }
            SeekFrom::Current(offset) => {
                if offset >= 0 {
                    *pos += offset as u64;
                } else {
                    let abs_offset = (-offset) as u64;
                    if abs_offset > *pos {
                        *pos = 0;
                    } else {
                        *pos -= abs_offset;
                    }
                }
                Ok(*pos)
            }
            SeekFrom::End(offset) => {
                let file_size = end_size;

                let new_pos = if offset >= 0 {
                    file_size.saturating_add(offset as u64)
                } else {
                    let abs_offset = (-offset) as u64;
                    if abs_offset > file_size {
                        0
                    } else {
                        file_size - abs_offset
                    }
                };

                *pos = new_pos;
                Ok(*pos)
            }
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn sync(&self) -> Result<(), StreamError> {
        self.sync_to_disk()
    }
}

impl PageCacheCapable for Ext2FileObject {
    fn cache_id(&self) -> crate::fs::vfs_v2::cache::CacheId {
        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .expect("Ext2FileObject: filesystem gone");
        let ext2_fs = fs
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .expect("Ext2FileObject: invalid filesystem type");

        let fs_id = ext2_fs.fs_id().get();
        let cache_id = (fs_id << 32) | self.file_id;
        crate::fs::vfs_v2::cache::CacheId::new(cache_id)
    }
}

impl crate::object::capability::selectable::Selectable for Ext2FileObject {
    fn current_ready(
        &self,
        interest: crate::object::capability::selectable::ReadyInterest,
    ) -> crate::object::capability::selectable::ReadySet {
        let mut set = crate::object::capability::selectable::ReadySet::none();
        if interest.read {
            set.read = true;
        }
        if interest.write {
            set.write = true;
        }
        if interest.except {
            set.except = false;
        }
        set
    }

    fn wait_until_ready(
        &self,
        _interest: crate::object::capability::selectable::ReadyInterest,
        _trapframe: &mut crate::arch::Trapframe,
        _timeout_ticks: Option<u64>,
        _min_wait_ticks: u64,
    ) -> crate::object::capability::selectable::SelectWaitOutcome {
        crate::object::capability::selectable::SelectWaitOutcome::Ready
    }

    fn is_nonblocking(&self) -> bool {
        true
    }
}

impl Drop for Ext2FileObject {
    fn drop(&mut self) {
        for _ in 0..*self.mappings.get_mut() {
            PageCacheManager::global().set_object_locked(self.cache_id(), false);
        }
        if let Err(e) = self.sync_to_disk() {
            crate::println!(
                "[ext2] Drop: sync_to_disk failed for inode {}: {:?}",
                self.inode_number,
                e
            );
        }
        #[cfg(test)]
        crate::println!(
            "[ext2] Drop: File object dropped for inode {}",
            self.inode_number
        );
    }
}

/// ext2 Directory Object
///
/// Handles directory operations for directories in the ext2 filesystem.
#[derive(Debug)]
pub struct Ext2DirectoryObject {
    open_guard: Option<super::Ext2OpenGuard>,
    /// Inode number of the directory
    inode_number: u32,
    /// File ID
    file_id: u64,
    /// Current position in directory listing
    position: IrqSpinLock<u64>,
    /// Weak reference to the filesystem
    filesystem: IrqRwSpinLock<Option<Weak<dyn FileSystemOperations>>>,
    /// Cached directory entries to avoid re-reading on every access
    cached_entries: IrqSpinLock<Option<Arc<Vec<crate::fs::DirectoryEntryInternal>>>>,
    /// Cache generation (based on directory modification time) to detect stale cache
    cache_generation: IrqSpinLock<u32>,
}

impl Ext2DirectoryObject {
    pub(super) fn with_open_guard(
        inode_number: u32,
        file_id: u64,
        guard: super::Ext2OpenGuard,
    ) -> Self {
        let mut object = Self::new(inode_number, file_id);
        object.open_guard = Some(guard);
        object
    }

    /// Create a new ext2 directory object
    pub fn new(inode_number: u32, file_id: u64) -> Self {
        Self {
            open_guard: None,
            inode_number,
            file_id,
            position: IrqSpinLock::new(0),
            filesystem: IrqRwSpinLock::new(None),
            cached_entries: IrqSpinLock::new(None),
            cache_generation: IrqSpinLock::new(0),
        }
    }

    /// Set the filesystem reference
    pub fn set_filesystem(&self, fs: Weak<dyn FileSystemOperations>) {
        *self.filesystem.write() = Some(fs);
    }

    /// Get cached directory entries or read them if not cached
    fn get_cached_entries(
        &self,
    ) -> Result<Arc<Vec<crate::fs::DirectoryEntryInternal>>, StreamError> {
        let filesystem = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak_fs| weak_fs.upgrade())
            .ok_or(StreamError::IoError)?;

        let ext2_fs = filesystem
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(StreamError::IoError)?;

        // Get current directory inode to check modification time
        let current_inode = match ext2_fs.read_inode(self.inode_number) {
            Ok(inode) => inode,
            Err(_) => return Err(StreamError::IoError),
        };

        let current_generation = current_inode.mtime;

        // Check if we have cached entries and if they're still valid
        {
            let cached = self.cached_entries.lock();
            let cache_gen = *self.cache_generation.lock();
            if let Some(ref entries) = *cached {
                if cache_gen == current_generation {
                    return Ok(entries.clone());
                }
            }
        }

        // Read directory entries
        let entries = match ext2_fs.read_directory_entries(&current_inode) {
            Ok(entries) => entries,
            Err(_) => return Err(StreamError::IoError),
        };

        // Convert to internal directory entries with detailed file type detection
        let mut all_entries = Vec::new();

        for entry in entries {
            if entry.entry.inode == 0 {
                continue; // Skip deleted entries
            }

            // Detailed file type detection based on ext2 file_type field
            let inode_num = entry.entry.inode; // Copy to avoid alignment issues
            let file_type = match entry.entry.file_type {
                1 => FileType::RegularFile, // EXT2_FT_REG_FILE
                2 => FileType::Directory,   // EXT2_FT_DIR
                3 => {
                    // EXT2_FT_CHRDEV - Character device
                    // For device files, we need device information
                    // Extract device ID from inode's block array
                    let device_id = match ext2_fs.read_inode(inode_num) {
                        Ok(inode) => {
                            // ext2 stores device ID in block[0] for special files
                            inode.block[0] as usize
                        }
                        Err(_) => 0,
                    };
                    FileType::CharDevice(DeviceFileInfo {
                        device_id,
                        device_type: crate::device::DeviceType::Char,
                    })
                }
                4 => {
                    // EXT2_FT_BLKDEV - Block device
                    // Extract device ID from inode's block array
                    let device_id = match ext2_fs.read_inode(inode_num) {
                        Ok(inode) => {
                            // ext2 stores device ID in block[0] for special files
                            inode.block[0] as usize
                        }
                        Err(_) => 0,
                    };
                    FileType::BlockDevice(DeviceFileInfo {
                        device_id,
                        device_type: crate::device::DeviceType::Block,
                    })
                }
                5 => FileType::Pipe, // EXT2_FT_FIFO
                6 => FileType::Socket(SocketFileInfo {
                    socket_id: crate::fs::UNBOUND_SOCKET_ID,
                }), // EXT2_FT_SOCK - Socket ID will be bound at runtime
                7 => {
                    // EXT2_FT_SYMLINK - Symbolic link
                    // Read the actual symlink target from the inode using the new method
                    let target = match ext2_fs.read_inode(inode_num) {
                        Ok(inode) => inode
                            .read_symlink_target(ext2_fs)
                            .unwrap_or_else(|_| format!("<symlink:{}>", inode_num)),
                        Err(_) => String::new(),
                    };
                    FileType::SymbolicLink(target)
                }
                _ => FileType::Unknown, // Unknown file type
            };

            all_entries.push(crate::fs::DirectoryEntryInternal {
                name: entry.name,
                file_type,
                size: 0, // Refreshed from inode/page-cache metadata when returned to the caller.
                file_id: inode_num as u64, // Use copied inode number
                metadata: None,
            });
        }

        // Sort entries by file_id for consistent ordering
        all_entries.sort_by_key(|entry| entry.file_id);

        // Each stream read returns just one entry. Share an immutable snapshot
        // instead of cloning every name under the IRQ-disabled cache lock for
        // every read (quadratic allocation/copy work for a full getdents scan).
        let all_entries = Arc::new(all_entries);

        // Cache the entries with current generation
        {
            let mut cached = self.cached_entries.lock();
            let mut cache_gen = self.cache_generation.lock();
            *cached = Some(all_entries.clone());
            *cache_gen = current_generation;
        }

        Ok(all_entries)
    }
}

impl StreamOps for Ext2DirectoryObject {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        // Use cached entries to avoid re-reading directory on every call
        let all_entries = self.get_cached_entries()?;

        // position is the entry index
        let position = *self.position.lock() as usize;

        if position >= all_entries.len() {
            return Ok(0); // EOF
        }

        // Get current entry
        let internal_entry = &all_entries[position];

        // Convert to binary format
        let mut dir_entry = crate::fs::DirectoryEntry::from_internal(internal_entry);
        // Directory membership can be cached, but file sizes can change without
        // modifying the parent directory. Refresh only the entry being returned.
        let filesystem = self.filesystem.read().clone().ok_or(StreamError::Closed)?;
        let node = Ext2Node::new(
            internal_entry.file_id as u32,
            internal_entry.file_type.clone(),
            internal_entry.file_id,
        );
        node.set_filesystem(filesystem);
        dir_entry.size = node.metadata().map_err(StreamError::from)?.size as u64;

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
        *self.position.lock() += 1;

        Ok(entry_size)
    }

    fn write(&self, _buffer: &[u8]) -> Result<usize, StreamError> {
        Err(StreamError::IoError)
    }
}

impl ControlOps for Ext2DirectoryObject {}

impl MemoryMappingOps for Ext2DirectoryObject {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        Err("Memory mapping not supported for directories")
    }

    fn supports_mmap(&self) -> bool {
        false
    }
}

impl FileObject for Ext2DirectoryObject {
    fn metadata(&self) -> Result<FileMetadata, StreamError> {
        // Get filesystem reference
        let fs = self
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or(StreamError::Closed)?;

        // Downcast to Ext2FileSystem
        let ext2_fs = fs
            .as_any()
            .downcast_ref::<Ext2FileSystem>()
            .ok_or(StreamError::NotSupported)?;

        // Read inode metadata
        let inode = ext2_fs
            .read_inode(self.inode_number)
            .map_err(|_| StreamError::IoError)?;

        let permissions = FilePermission::Inode(ext2_fs.inode_access(&inode));

        Ok(FileMetadata {
            file_type: FileType::Directory,
            size: inode.get_size() as usize, // 32 bits for a directory
            permissions,
            created_time: inode.ctime as u64,
            modified_time: inode.mtime as u64,
            accessed_time: inode.atime as u64,
            file_id: self.file_id,
            link_count: inode.links_count as u32,
        })
    }

    fn seek(&self, whence: SeekFrom) -> Result<u64, StreamError> {
        let mut pos = self.position.lock();

        match whence {
            SeekFrom::Start(offset) => {
                *pos = offset;
                Ok(*pos)
            }
            _ => Err(StreamError::IoError),
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl crate::object::capability::selectable::Selectable for Ext2DirectoryObject {
    fn current_ready(
        &self,
        interest: crate::object::capability::selectable::ReadyInterest,
    ) -> crate::object::capability::selectable::ReadySet {
        let mut set = crate::object::capability::selectable::ReadySet::none();
        if interest.read {
            set.read = true;
        }
        if interest.write {
            set.write = true;
        }
        if interest.except {
            set.except = false;
        }
        set
    }

    fn wait_until_ready(
        &self,
        _interest: crate::object::capability::selectable::ReadyInterest,
        _trapframe: &mut crate::arch::Trapframe,
        _timeout_ticks: Option<u64>,
        _min_wait_ticks: u64,
    ) -> crate::object::capability::selectable::SelectWaitOutcome {
        crate::object::capability::selectable::SelectWaitOutcome::Ready
    }

    fn is_nonblocking(&self) -> bool {
        true
    }
}

/// ext2 Character Device File Object
///
/// Handles character device operations through ext2 device files.
pub struct Ext2CharDeviceFileObject {
    device: crate::device::manager::SharedDevice,
    open_guard: Option<super::Ext2OpenGuard>,
    /// Device file info
    device_info: DeviceFileInfo,
    /// File ID
    file_id: u64,
    /// Current position in the device (for seekable devices)
    position: IrqSpinLock<u64>,
    /// Weak reference to the filesystem
    filesystem: IrqRwSpinLock<Option<Weak<dyn FileSystemOperations>>>,
}

impl Ext2CharDeviceFileObject {
    pub(super) fn with_open_guard(
        device_info: DeviceFileInfo,
        file_id: u64,
        guard: super::Ext2OpenGuard,
    ) -> Result<Self, FileSystemError> {
        let mut object = Self::new(device_info, file_id)?;
        object.open_guard = Some(guard);
        Ok(object)
    }

    /// Create a new ext2 character device file object
    pub fn new(device_info: DeviceFileInfo, file_id: u64) -> Result<Self, FileSystemError> {
        let device =
            crate::shield::access::device_for_open(DeviceManager::get_manager(), device_info)?;
        Ok(Self {
            device,
            open_guard: None,
            device_info,
            file_id,
            position: IrqSpinLock::new(0),
            filesystem: IrqRwSpinLock::new(None),
        })
    }

    /// Set the filesystem reference
    pub fn set_filesystem(&self, fs: Weak<dyn FileSystemOperations>) {
        *self.filesystem.write() = Some(fs);
    }
}

impl StreamOps for Ext2CharDeviceFileObject {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        self.device
            .as_char_device()
            .ok_or(StreamError::NotSupported)?
            .try_read(buffer)
    }

    fn write(&self, buffer: &[u8]) -> Result<usize, StreamError> {
        self.device
            .as_char_device()
            .ok_or(StreamError::NotSupported)?
            .write(buffer)
            .map_err(|_| StreamError::IoError)
    }
}

impl ControlOps for Ext2CharDeviceFileObject {
    fn control(&self, command: u32, arg: usize) -> Result<i32, &'static str> {
        // Character devices can support control operations
        // For now, return not supported
        let _ = (command, arg);
        Err("Control operation not supported")
    }
}

impl MemoryMappingOps for Ext2CharDeviceFileObject {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        // Most character devices don't support memory mapping
        Err("Memory mapping not supported")
    }
}

impl FileObject for Ext2CharDeviceFileObject {
    fn metadata(&self) -> Result<FileMetadata, StreamError> {
        if let Some(guard) = &self.open_guard {
            let filesystem = self
                .filesystem
                .read()
                .as_ref()
                .and_then(Weak::upgrade)
                .ok_or(StreamError::Closed)?;
            let fs = filesystem
                .as_any()
                .downcast_ref::<Ext2FileSystem>()
                .ok_or(StreamError::NotSupported)?;
            let inode = fs.read_inode(guard.inode).map_err(StreamError::from)?;
            return Ok(FileMetadata {
                file_type: FileType::CharDevice(self.device_info),
                size: 0,
                permissions: FilePermission::Inode(fs.inode_access(&inode)),
                created_time: u64::from(inode.get_ctime()),
                modified_time: u64::from(inode.get_mtime()),
                accessed_time: u64::from(inode.get_atime()),
                file_id: self.file_id,
                link_count: u32::from(inode.get_links_count()),
            });
        }
        Ok(FileMetadata {
            file_type: FileType::CharDevice(self.device_info),
            size: 0, // Character devices don't have a meaningful size
            permissions: FilePermission::Capabilities {
                read: true,
                write: true,
                execute: false,
            },
            created_time: 0,
            modified_time: 0,
            accessed_time: 0,
            file_id: self.file_id,
            link_count: 1,
        })
    }

    fn seek(&self, whence: SeekFrom) -> Result<u64, StreamError> {
        if let Some(char_device) = self.device.as_char_device() {
            if char_device.can_seek() {
                let mut pos = self.position.lock();
                match whence {
                    SeekFrom::Start(offset) => {
                        *pos = offset;
                        Ok(*pos)
                    }
                    SeekFrom::Current(offset) => {
                        if offset >= 0 {
                            *pos = (*pos).saturating_add(offset as u64);
                        } else {
                            *pos = (*pos).saturating_sub((-offset) as u64);
                        }
                        Ok(*pos)
                    }
                    SeekFrom::End(_) => {
                        // Most character devices don't have a meaningful end
                        Err(StreamError::NotSupported)
                    }
                }
            } else {
                Err(StreamError::NotSupported)
            }
        } else {
            Err(StreamError::NotSupported)
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Selectable for Ext2CharDeviceFileObject {
    fn current_ready(&self, interest: ReadyInterest) -> ReadySet {
        self.device.current_ready(interest)
    }

    fn wait_until_ready(
        &self,
        interest: ReadyInterest,
        trapframe: &mut crate::arch::Trapframe,
        timeout_ticks: Option<u64>,
        min_wait_ticks: u64,
    ) -> SelectWaitOutcome {
        self.device
            .wait_until_ready(interest, trapframe, timeout_ticks, min_wait_ticks)
    }
}
