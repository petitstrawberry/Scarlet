//! FAT32 VFS Node Implementation
//!
//! This module implements the VfsNode trait for FAT32 filesystem nodes.
//! It provides the interface between the VFS layer and FAT32-specific node data.

use crate::sync::{IrqRwSpinLock, IrqSpinLock, Mutex};
use alloc::{
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{
    any::Any,
    fmt::Debug,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::fs::{
    FileMetadata, FileObject, FilePermission, FileSystemError, FileSystemErrorKind, FileType,
    SeekFrom,
};
use crate::object::capability::{ControlOps, MemoryMappingOps, StreamError, StreamOps};

use crate::environment::PAGE_SIZE;
use crate::fs::vfs_v2::cache::PageCacheCapable;
use crate::fs::vfs_v2::core::{FileSystemOperations, VfsNode};
use crate::mem::page_cache::{PageCacheManager, PinnedPage};
use crate::object::capability::file::lock_file_operation;
use crate::vm::addr::phys_to_virt;

/// FAT32 filesystem node
///
/// This structure represents a file or directory in the FAT32 filesystem.
/// It implements the VfsNode trait to integrate with the VFS v2 architecture.
/// Content is read/written directly from/to the block device, not stored in memory.
pub struct Fat32Node {
    /// Node name
    pub name: IrqRwSpinLock<String>,
    /// File type (file or directory)
    pub file_type: IrqRwSpinLock<FileType>,
    /// File metadata
    pub metadata: IrqRwSpinLock<FileMetadata>,
    /// Child nodes (for directories) - cached, but loaded from disk on demand
    pub children: IrqRwSpinLock<BTreeMap<String, Arc<dyn VfsNode>>>,
    /// On-disk parent directory, retained across independently opened nodes.
    pub parent_cluster: IrqRwSpinLock<u32>,
    /// Reference to filesystem
    pub filesystem: IrqRwSpinLock<Option<Weak<dyn FileSystemOperations>>>,
    /// Starting cluster number in FAT32
    pub cluster: IrqRwSpinLock<u32>,
    /// Directory entries loaded flag (for directories)
    pub children_loaded: IrqRwSpinLock<bool>,
}

impl Debug for Fat32Node {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Fat32Node")
            .field("name", &self.name.read())
            .field("file_type", &self.file_type.read())
            .field("metadata", &self.metadata.read())
            .field("cluster", &self.cluster.read())
            .field("children_loaded", &self.children_loaded.read())
            .field("parent_cluster", &self.parent_cluster.read())
            .finish()
    }
}

impl Fat32Node {
    /// Create a new regular file node
    pub fn new_file(name: String, file_id: u64, cluster: u32) -> Self {
        Self {
            name: IrqRwSpinLock::new(name),
            file_type: IrqRwSpinLock::new(FileType::RegularFile),
            metadata: IrqRwSpinLock::new(FileMetadata {
                file_type: FileType::RegularFile,
                size: 0,
                permissions: FilePermission::Inode(crate::shield::access::InodeAccess {
                    owner: crate::shield::identity::ActiveIdentity {
                        principal: crate::shield::identity::Principal(0),
                        group: crate::shield::identity::Group(0),
                    },
                    mode: 0o644,
                }),
                created_time: 0, // TODO: Convert FAT32 timestamps
                modified_time: 0,
                accessed_time: 0,
                file_id,
                link_count: 1,
            }),
            children: IrqRwSpinLock::new(BTreeMap::new()),
            parent_cluster: IrqRwSpinLock::new(0),
            filesystem: IrqRwSpinLock::new(None),
            cluster: IrqRwSpinLock::new(cluster),
            children_loaded: IrqRwSpinLock::new(false),
        }
    }

    /// Create a new directory node
    pub fn new_directory(name: String, file_id: u64, cluster: u32) -> Self {
        Self {
            name: IrqRwSpinLock::new(name),
            file_type: IrqRwSpinLock::new(FileType::Directory),
            metadata: IrqRwSpinLock::new(FileMetadata {
                file_type: FileType::Directory,
                size: 0,
                permissions: FilePermission::Inode(crate::shield::access::InodeAccess {
                    owner: crate::shield::identity::ActiveIdentity {
                        principal: crate::shield::identity::Principal(0),
                        group: crate::shield::identity::Group(0),
                    },
                    mode: 0o755,
                }),
                created_time: 0, // TODO: Convert FAT32 timestamps
                modified_time: 0,
                accessed_time: 0,
                file_id,
                link_count: 1,
            }),
            children: IrqRwSpinLock::new(BTreeMap::new()),
            parent_cluster: IrqRwSpinLock::new(0),
            filesystem: IrqRwSpinLock::new(None),
            cluster: IrqRwSpinLock::new(cluster),
            children_loaded: IrqRwSpinLock::new(false),
        }
    }

    /// Set the filesystem reference
    pub fn set_filesystem(&self, filesystem: Weak<dyn FileSystemOperations>) {
        *self.filesystem.write() = Some(filesystem);
    }

    /// Get the starting cluster number
    pub fn cluster(&self) -> u32 {
        *self.cluster.read()
    }

    /// Set the starting cluster number
    pub fn set_cluster(&self, cluster: u32) {
        *self.cluster.write() = cluster;
    }
}

impl VfsNode for Fat32Node {
    fn id(&self) -> u64 {
        self.metadata.read().file_id
    }

    fn filesystem(&self) -> Option<Weak<dyn FileSystemOperations>> {
        self.filesystem.read().clone()
    }

    fn file_type(&self) -> Result<FileType, FileSystemError> {
        Ok(self.file_type.read().clone())
    }

    fn metadata(&self) -> Result<FileMetadata, FileSystemError> {
        Ok(self.metadata.read().clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Clone for Fat32Node {
    fn clone(&self) -> Self {
        Self {
            name: IrqRwSpinLock::new(self.name.read().clone()),
            file_type: IrqRwSpinLock::new(self.file_type.read().clone()),
            metadata: IrqRwSpinLock::new(self.metadata.read().clone()),
            children: IrqRwSpinLock::new(self.children.read().clone()),
            parent_cluster: IrqRwSpinLock::new(*self.parent_cluster.read()),
            filesystem: IrqRwSpinLock::new(self.filesystem.read().clone()),
            cluster: IrqRwSpinLock::new(*self.cluster.read()),
            children_loaded: IrqRwSpinLock::new(*self.children_loaded.read()),
        }
    }
}

/// FAT32 file object for regular files
pub struct Fat32FileObject {
    /// Reference to the FAT32 node
    node: Arc<Fat32Node>,
    /// Current file position
    position: IrqRwSpinLock<usize>,
    /// Parent directory cluster (for directory entry updates)
    parent_cluster: u32,
    /// File-level dirty flag to avoid unnecessary writeback
    dirty: IrqSpinLock<bool>,
    /// Active mmap ranges keyed by starting virtual address
    mmap_ranges: IrqRwSpinLock<BTreeMap<usize, MmapRange>>,
    /// Every page that a fault put into a page table, by physical address. The
    /// pins keep them until the file object goes, which no mapping outlives.
    mapped_pages: IrqSpinLock<BTreeMap<u64, PinnedPage>>,
    /// Serializes what changes the contents or writes them back.
    io: Mutex<()>,
    /// How many bytes the file has in its clusters; the rest of its size is
    /// only cached. Held while the file moves to other clusters, and with them
    /// to another cache id, which does not sleep.
    stored: IrqSpinLock<usize>,
    /// Counts these moves.
    moves: AtomicUsize,
}

impl Fat32FileObject {
    pub fn new(node: Arc<Fat32Node>, parent_cluster: u32) -> Self {
        let stored = node.metadata.read().size;
        Self {
            node,
            position: IrqRwSpinLock::new(0),
            parent_cluster,
            dirty: IrqSpinLock::new(false),
            mmap_ranges: IrqRwSpinLock::new(BTreeMap::new()),
            mapped_pages: IrqSpinLock::new(BTreeMap::new()),
            io: Mutex::new(()),
            stored: IrqSpinLock::new(stored),
            moves: AtomicUsize::new(0),
        }
    }

    /// Pin a page of the file, loading it if it is not cached. A move only
    /// changes the id of a pinned page, so what the caller does to it is done
    /// to the file.
    fn pin_page(&self, page_index: u64) -> Result<PinnedPage, &'static str> {
        let fs = self
            .node
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or("filesystem gone")?;
        let fat32_fs = fs
            .as_any()
            .downcast_ref::<crate::fs::vfs_v2::drivers::fat32::Fat32FileSystem>()
            .ok_or("bad fs type")?;
        let page_start = page_index as usize * PAGE_SIZE;
        loop {
            let (moves, cache_id, cluster, stored) = {
                let stored = self.stored.lock();
                (
                    self.moves.load(Ordering::Acquire),
                    self.cache_id(),
                    self.node.cluster(),
                    *stored,
                )
            };
            let has_not_moved = || self.moves.load(Ordering::Acquire) == moves;
            let pinned = PageCacheManager::global().pin_or_load_if(
                cache_id,
                page_index,
                |paddr| {
                    let valid = stored.saturating_sub(page_start).min(PAGE_SIZE);
                    if valid > 0 {
                        fat32_fs
                            .read_page_content(cluster, page_index, paddr)
                            .map_err(|_| "fat32: read_page_content failed")?;
                    }
                    // The rest of the last cluster is not the file's.
                    // SAFETY: paddr is a freshly-allocated page from the page cache.
                    unsafe {
                        core::ptr::write_bytes(
                            (phys_to_virt(paddr) as *mut u8).add(valid),
                            0,
                            PAGE_SIZE - valid,
                        );
                    }
                    Ok(())
                },
                has_not_moved,
            );
            match pinned {
                Ok(Some(pinned)) => return Ok(pinned),
                // The clusters may have been freed while they were read.
                Err(error) if has_not_moved() => return Err(error),
                _ => {}
            }
        }
    }

    /// Write back current page-cache-backed content to disk if dirty.
    fn sync_to_disk(&self) -> Result<(), StreamError> {
        // Even a clean file may be in the middle of another writeback.
        let _io = lock_file_operation(&self.io)?;
        // Clear the flag first: a fault can set it again during the writeback.
        let was_dirty = core::mem::replace(&mut *self.dirty.lock(), false);
        let size = self.node.metadata.read().size;
        if size > 0 && !was_dirty {
            return Ok(());
        }
        let result = self.write_back(size);
        if result.is_err() && was_dirty {
            *self.dirty.lock() = true;
        }
        result
    }

    /// The caller holds `io`.
    fn write_back(&self, size: usize) -> Result<(), StreamError> {
        let fs = self
            .node
            .filesystem
            .read()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or(StreamError::Closed)?;
        let fat32_fs = fs
            .as_any()
            .downcast_ref::<crate::fs::vfs_v2::drivers::fat32::Fat32FileSystem>()
            .ok_or(StreamError::NotSupported)?;
        let current_cluster = self.node.cluster();
        if size == 0 {
            if current_cluster != 0 {
                self.update_directory_entry(fat32_fs, current_cluster, 0)?;
            }
            return Ok(());
        }

        let buffer = self.copy_contents(size, size)?;
        self.replace_contents(fat32_fs, &buffer, None)
    }

    /// Copy the first `len` bytes into a zeroed buffer of `size` bytes.
    fn copy_contents(&self, len: usize, size: usize) -> Result<Vec<u8>, StreamError> {
        let mut buffer = vec![0; size];
        for (page_index, chunk) in buffer[..len].chunks_mut(PAGE_SIZE).enumerate() {
            let pinned = self
                .pin_page(page_index as u64)
                .map_err(|_| StreamError::IoError)?;
            // SAFETY: the pin keeps the whole page, and a chunk is no longer.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    phys_to_virt(pinned.paddr()) as *const u8,
                    chunk.as_mut_ptr(),
                    chunk.len(),
                );
            }
        }
        Ok(buffer)
    }

    /// Write `contents` to new clusters and make them the file's, or leave
    /// the file as it is. The old ones are freed last: until then, loaders read them, and
    /// no other file can get their number, and with it their cache id. The
    /// caller holds `io`.
    fn replace_contents(
        &self,
        fat32_fs: &crate::fs::vfs_v2::drivers::fat32::Fat32FileSystem,
        contents: &[u8],
        valid: Option<usize>,
    ) -> Result<(), StreamError> {
        let old_cluster = self.node.cluster();
        let cluster = fat32_fs
            .write_file_content(contents)
            .map_err(|_| StreamError::IoError)?;
        if let Err(error) = self.update_directory_entry(fat32_fs, cluster, contents.len()) {
            // After an I/O error the entry may refer to the new clusters. Only
            // that of a removed file surely does not.
            if matches!(&error, StreamError::FileSystemError(error)
                if error.kind == FileSystemErrorKind::NotFound)
            {
                let _ = fat32_fs.free_cluster_chain(cluster);
            }
            return Err(error);
        }
        self.move_to_cluster(fat32_fs, cluster, contents.len(), valid);
        if let Err(error) = fat32_fs.free_cluster_chain(old_cluster) {
            // The new contents are in place; this only leaks space.
            crate::println!("[FAT32] Error: Failed to free old clusters: {:?}", error);
        }
        Ok(())
    }

    /// Record that the file is the `size` bytes in the chain at `cluster`, 0
    /// for an empty file. The cached pages, which mappings may show, stay the
    /// file's, with zeros past `valid` if that is given.
    fn move_to_cluster(
        &self,
        fat32_fs: &crate::fs::vfs_v2::drivers::fat32::Fat32FileSystem,
        cluster: u32,
        size: usize,
        valid: Option<usize>,
    ) {
        // The old cluster will go to another file, which then has its number.
        let file_id = if cluster == 0 {
            fat32_fs.generate_file_id()
        } else {
            cluster as u64
        };
        let mut stored = self.stored.lock();
        // From here on, loaders publish nothing under the old id.
        self.moves.fetch_add(1, Ordering::Release);
        let old_cache_id = self.cache_id();
        if let Some(valid) = valid {
            PageCacheManager::global().zero_cached_tail(old_cache_id, valid);
        }
        *self.node.cluster.write() = cluster;
        {
            let mut metadata = self.node.metadata.write();
            metadata.file_id = file_id;
            metadata.size = size;
        }
        PageCacheManager::global().rename_object(old_cache_id, self.cache_id());
        *stored = size;
    }

    /// Write to the cache at `offset`. A failure after some bytes gives a
    /// short count. The caller holds `io`.
    fn write_cached(&self, offset: usize, buffer: &[u8]) -> Result<usize, StreamError> {
        let mut written = 0usize;
        while written < buffer.len() {
            let page_index = ((offset + written) / PAGE_SIZE) as u64;
            let page_off = (offset + written) % PAGE_SIZE;
            let chunk = core::cmp::min(buffer.len() - written, PAGE_SIZE - page_off);
            let pinned = match self.pin_page(page_index) {
                Ok(pinned) => pinned,
                Err(_) if written > 0 => break,
                Err(_) => return Err(StreamError::IoError),
            };
            // SAFETY: the pin keeps the whole page, and the chunk ends in it.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    buffer.as_ptr().add(written),
                    (phys_to_virt(pinned.paddr()) as *mut u8).add(page_off),
                    chunk,
                );
            }
            pinned.mark_dirty();
            written += chunk;
        }

        if written > 0 {
            let mut metadata = self.node.metadata.write();
            metadata.size = metadata.size.max(offset + written);
            drop(metadata);
            *self.dirty.lock() = true;
        }
        Ok(written)
    }

    /// Update the directory entry for this file
    fn update_directory_entry(
        &self,
        fat32_fs: &crate::fs::vfs_v2::drivers::fat32::Fat32FileSystem,
        cluster: u32,
        size: usize,
    ) -> Result<(), StreamError> {
        // Determine the actual parent cluster to use
        let actual_parent_cluster = if self.parent_cluster == 0 {
            // For files in root directory, use the root cluster
            fat32_fs.root_cluster
        } else {
            self.parent_cluster
        };

        // crate::println!("[FAT32] Debug: parent_cluster={}, actual_parent_cluster={}, updating file with cluster={}, size={}",
        //                        self.parent_cluster, actual_parent_cluster, cluster, size);

        // Create updated directory entry
        let filename = self.node.name.read().clone();
        // crate::println!("[FAT32] Debug: Updating directory entry for filename: '{}'", filename);

        let dir_entry =
            crate::fs::vfs_v2::drivers::fat32::structures::Fat32DirectoryEntry::new_file(
                &filename,
                cluster,
                size as u32,
            );

        // Write the updated directory entry
        match fat32_fs.update_directory_entry(actual_parent_cluster, &filename, &dir_entry) {
            Ok(()) => {
                // crate::println!("[FAT32] Debug: Successfully updated directory entry");
                Ok(())
            }
            Err(e) => {
                crate::println!("[FAT32] Error: Failed to update directory entry: {:?}", e);
                Err(match e.kind {
                    FileSystemErrorKind::NotFound => e.into(),
                    _ => StreamError::IoError,
                })
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct MmapRange {
    vaddr_start: usize,
    vaddr_end: usize,
    offset: usize,
}

impl Debug for Fat32FileObject {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Fat32FileObject")
            .field("node", &self.node.name.read())
            .field("position", &self.position.read())
            .field("dirty", &self.dirty.lock())
            .finish()
    }
}

impl StreamOps for Fat32FileObject {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        let file_size = self.node.metadata.read().size;
        let mut pos = *self.position.read();
        if pos >= file_size {
            return Ok(0);
        }

        let mut total_read = 0usize;
        while total_read < buffer.len() && pos < file_size {
            let page_index = (pos / PAGE_SIZE) as u64;
            let offset_in_page = pos % PAGE_SIZE;
            let pinned = self
                .pin_page(page_index)
                .map_err(|_| StreamError::IoError)?;

            unsafe {
                let src = (phys_to_virt(pinned.paddr()) as *const u8).add(offset_in_page);
                let remaining_in_page = PAGE_SIZE - offset_in_page;
                let remaining_file = file_size - pos;
                let remaining_buf = buffer.len() - total_read;
                let chunk = core::cmp::min(
                    remaining_in_page,
                    core::cmp::min(remaining_file, remaining_buf),
                );
                core::ptr::copy_nonoverlapping(src, buffer.as_mut_ptr().add(total_read), chunk);
                total_read += chunk;
                pos += chunk;
            }
        }

        {
            let mut position = self.position.write();
            *position = pos;
        }
        Ok(total_read)
    }

    fn write(&self, buffer: &[u8]) -> Result<usize, StreamError> {
        let _io = lock_file_operation(&self.io)?;
        let position = *self.position.read();
        let written = self.write_cached(position, buffer)?;
        *self.position.write() = position + written;
        Ok(written)
    }
}

impl ControlOps for Fat32FileObject {
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("Control operations not supported for FAT32 files")
    }
}

impl MemoryMappingOps for Fat32FileObject {
    fn get_mapping_info(
        &self,
        offset: usize,
        _length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        if offset % PAGE_SIZE != 0 {
            return Err("Offset not page aligned");
        }

        let file_size = self.node.metadata.read().size;
        if file_size == 0 || offset >= file_size {
            return Err("Offset beyond file size");
        }

        // Zero asks for demand paging: every page comes from the page cache.
        Ok(crate::object::capability::MemoryMappingInfo::new(
            0, 0x3, true,
        ))
    }

    /// The first store to a page has to fault: that is what marks it dirty.
    fn fault_page_permissions(
        &self,
        access: &crate::object::capability::memory_mapping::AccessKind,
        default_permissions: usize,
    ) -> usize {
        if access.op == crate::object::capability::memory_mapping::AccessOp::Store {
            default_permissions
        } else {
            default_permissions & !(crate::vm::vmem::VirtualMemoryPermission::Write as usize)
        }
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

    fn on_unmapped(&self, _vaddr: usize, _length: usize) {
        // Keep the range, for what a partial unmap leaves of the mapping, and
        // the cached pages, which other mappings may show.
        let _ = self.sync_to_disk();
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

        let file_offset = range
            .offset
            .saturating_add(access.vaddr.saturating_sub(range.vaddr_start));

        let page_index = (file_offset / PAGE_SIZE) as u64;

        // Past the end this loads zeros. No lock is held: a fault may come where
        // sleeping is not possible.
        let pinned = self
            .pin_page(page_index)
            .map_err(|_| crate::object::capability::memory_mapping::ResolveFaultError::Invalid)?;

        // Zero what stores through a mapping left past the end of the file. A
        // writer at work may have extended it already, so then leave that.
        if let Some(_io) = self.io.try_lock() {
            let file_size = self.node.metadata.read().size;
            let page_start = (file_offset / PAGE_SIZE) * PAGE_SIZE;
            if page_start < file_size && page_start + PAGE_SIZE > file_size {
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
            *self.dirty.lock() = true;
        }

        let paddr_page_base = pinned.paddr();
        let already_kept = self.mapped_pages.lock().insert(paddr_page_base, pinned);
        drop(already_kept);
        Ok(
            crate::object::capability::memory_mapping::ResolveFaultResult {
                paddr_page_base,
                is_tail: false,
            },
        )
    }
}

impl FileObject for Fat32FileObject {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, StreamError> {
        let file_size = self.node.metadata.read().size;
        let off = usize::try_from(offset).map_err(|_| StreamError::InvalidArgument)?;
        if off >= file_size {
            return Ok(0);
        }

        let mut total_read = 0usize;
        while total_read < buffer.len() && off + total_read < file_size {
            let absolute = off + total_read;
            let page_index = (absolute / PAGE_SIZE) as u64;
            let offset_in_page = absolute % PAGE_SIZE;

            let pinned = self
                .pin_page(page_index)
                .map_err(|_| StreamError::IoError)?;

            unsafe {
                let src = (phys_to_virt(pinned.paddr()) as *const u8).add(offset_in_page);
                let remaining_in_page = PAGE_SIZE - offset_in_page;
                let remaining_file = file_size - (off + total_read);
                let remaining_buf = buffer.len() - total_read;
                let chunk = core::cmp::min(
                    remaining_in_page,
                    core::cmp::min(remaining_file, remaining_buf),
                );
                core::ptr::copy_nonoverlapping(src, buffer.as_mut_ptr().add(total_read), chunk);
                total_read += chunk;
            }
        }

        Ok(total_read)
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> Result<usize, StreamError> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let off = usize::try_from(offset).map_err(|_| StreamError::InvalidArgument)?;
        let _io = lock_file_operation(&self.io)?;
        self.write_cached(off, buffer)
    }

    fn truncate(&self, size: u64) -> Result<(), StreamError> {
        if *self.node.file_type.read() != FileType::RegularFile {
            return Err(StreamError::from(FileSystemError::new(
                FileSystemErrorKind::IsADirectory,
                "Cannot truncate non-regular file",
            )));
        }

        let new_size = usize::try_from(size).map_err(|_| StreamError::InvalidArgument)?;
        let _io = lock_file_operation(&self.io)?;
        let old_size = self.node.metadata.read().size;
        if new_size == old_size {
            return Ok(());
        }

        let fs = self
            .node
            .filesystem
            .read()
            .as_ref()
            .and_then(|w| w.upgrade())
            .ok_or(StreamError::Closed)?;
        let fat32_fs = fs
            .as_any()
            .downcast_ref::<crate::fs::vfs_v2::drivers::fat32::Fat32FileSystem>()
            .ok_or(StreamError::NotSupported)?;

        // Empty replacement content must release the old chain too. Otherwise
        // every O_TRUNC update leaks the entire previous file on the volume.
        let copy_len = core::cmp::min(old_size, new_size);
        // As in sync_to_disk: a fault can set the flag again meanwhile.
        let was_dirty = core::mem::replace(&mut *self.dirty.lock(), false);
        let result = self
            .copy_contents(copy_len, new_size)
            .and_then(|contents| self.replace_contents(fat32_fs, &contents, Some(copy_len)));
        if result.is_err() && was_dirty {
            *self.dirty.lock() = true;
        }
        result?;

        let mut position = self.position.write();
        if *position > size as usize {
            *position = size as usize;
        }

        Ok(())
    }

    fn seek(&self, from: SeekFrom) -> Result<u64, StreamError> {
        let metadata = self.node.metadata.read();
        let file_size = metadata.size;
        let mut pos = self.position.write();

        let new_pos = match from {
            SeekFrom::Start(offset) => offset as usize,
            SeekFrom::End(offset) => {
                if offset < 0 {
                    file_size.saturating_sub((-offset) as usize)
                } else {
                    file_size + offset as usize
                }
            }
            SeekFrom::Current(offset) => {
                if offset < 0 {
                    pos.saturating_sub((-offset) as usize)
                } else {
                    *pos + offset as usize
                }
            }
        };

        *pos = new_pos;
        Ok(new_pos as u64)
    }

    fn metadata(&self) -> Result<crate::fs::FileMetadata, StreamError> {
        Ok(self.node.metadata.read().clone())
    }

    fn sync(&self) -> Result<(), StreamError> {
        self.sync_to_disk()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl PageCacheCapable for Fat32FileObject {
    fn cache_id(&self) -> crate::fs::vfs_v2::cache::CacheId {
        let fs = self
            .node
            .filesystem
            .read()
            .as_ref()
            .and_then(|w| w.upgrade())
            .expect("Fat32FileObject: filesystem gone");
        let fat32_fs = fs
            .as_any()
            .downcast_ref::<crate::fs::vfs_v2::drivers::fat32::Fat32FileSystem>()
            .expect("Fat32FileObject: invalid filesystem type");

        let fs_id = fat32_fs.fs_id().get();
        let file_key = self.node.metadata.read().file_id;
        let cache_id = (fs_id << 32) | file_key;
        crate::fs::vfs_v2::cache::CacheId::new(cache_id)
    }
}

impl crate::object::capability::selectable::Selectable for Fat32FileObject {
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

impl Drop for Fat32FileObject {
    fn drop(&mut self) {
        let _ = self.sync_to_disk();
    }
}

/// FAT32 directory object
pub struct Fat32DirectoryObject {
    /// Reference to the FAT32 node
    node: Arc<Fat32Node>,
    // Directory I/O can block. Keep the stream cursor and snapshot serialized
    // without disabling interrupts while reading the block device.
    state: Mutex<DirectoryState>,
}

struct DirectoryState {
    position: usize,
    entries: Option<Vec<crate::fs::DirectoryEntry>>,
}

impl Fat32DirectoryObject {
    pub fn new(node: Arc<Fat32Node>) -> Self {
        Self {
            node,
            state: Mutex::new(DirectoryState {
                position: 0,
                entries: None,
            }),
        }
    }

    fn load_entries(&self, state: &mut DirectoryState) -> Result<(), StreamError> {
        if state.entries.is_some() {
            return Ok(());
        }
        let filesystem = self
            .node
            .filesystem()
            .and_then(|fs| fs.upgrade())
            .ok_or(StreamError::Closed)?;
        let fat32 = filesystem
            .as_any()
            .downcast_ref::<super::Fat32FileSystem>()
            .ok_or(StreamError::NotSupported)?;
        let cluster = self.node.cluster();
        let mut entries = Vec::new();
        fat32
            .read_directory_entries(
                if cluster == 0 {
                    fat32.root_cluster
                } else {
                    cluster
                },
                &mut entries,
            )
            .map_err(StreamError::from)?;
        state.entries = Some(
            entries
                .iter()
                .map(|entry| {
                    crate::fs::DirectoryEntry::from_internal(&crate::fs::DirectoryEntryInternal {
                        name: entry.name(),
                        file_type: if entry.is_directory() {
                            FileType::Directory
                        } else {
                            FileType::RegularFile
                        },
                        size: entry.size() as usize,
                        file_id: entry.cluster() as u64,
                        metadata: None,
                    })
                })
                .collect(),
        );
        Ok(())
    }
}

impl Debug for Fat32DirectoryObject {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let position = self.state.lock().position;
        f.debug_struct("Fat32DirectoryObject")
            .field("node", &self.node.name.read())
            .field("position", &position)
            .finish()
    }
}

impl StreamOps for Fat32DirectoryObject {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let mut state = self.state.lock();
        self.load_entries(&mut state)?;
        let Some(entry) = state.entries.as_ref().unwrap().get(state.position) else {
            return Ok(0);
        };
        let size = entry.entry_size();
        if buffer.len() < size {
            return Err(StreamError::InvalidArgument);
        }
        // DirectoryEntry is the fixed native directory wire record. Its
        // fields, reserved bytes and complete name buffer are initialized.
        let bytes = unsafe { core::slice::from_raw_parts(entry as *const _ as *const u8, size) };
        buffer[..size].copy_from_slice(bytes);
        state.position += 1;
        Ok(size)
    }

    fn write(&self, _buffer: &[u8]) -> Result<usize, StreamError> {
        Err(StreamError::NotSupported)
    }
}

impl ControlOps for Fat32DirectoryObject {
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("Control operations not supported for FAT32 directories")
    }
}

impl MemoryMappingOps for Fat32DirectoryObject {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        Err("Memory mapping not supported for FAT32 directories")
    }

    fn on_mapped(&self, _vaddr: usize, _paddr: u64, _length: usize, _offset: usize) {
        // Not supported
    }

    fn on_unmapped(&self, _vaddr: usize, _length: usize) {
        // Not supported
    }

    fn supports_mmap(&self) -> bool {
        false
    }
}

impl FileObject for Fat32DirectoryObject {
    fn seek(&self, from: SeekFrom) -> Result<u64, StreamError> {
        let mut state = self.state.lock();
        let position = match from {
            SeekFrom::Start(offset) => offset as i128,
            SeekFrom::Current(offset) => state.position as i128 + offset as i128,
            SeekFrom::End(offset) => {
                self.load_entries(&mut state)?;
                state.entries.as_ref().unwrap().len() as i128 + offset as i128
            }
        };
        state.position = usize::try_from(position).map_err(|_| StreamError::SeekError)?;
        if matches!(from, SeekFrom::Start(0)) {
            state.entries = None;
        }
        Ok(state.position as u64)
    }

    fn metadata(&self) -> Result<crate::fs::FileMetadata, StreamError> {
        Ok(self.node.metadata.read().clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl crate::object::capability::selectable::Selectable for Fat32DirectoryObject {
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
