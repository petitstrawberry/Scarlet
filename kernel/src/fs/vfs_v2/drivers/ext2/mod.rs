//! ext2 Filesystem Implementation
//!
//! This module implements an ext2 filesystem driver for the VFS v2 architecture.
//! It provides support for reading and writing ext2 filesystems on block devices,
//! particularly designed to work with virtio-blk devices.
//!
//! ## Features
//!
//! - Full ext2 filesystem support
//! - Read and write operations
//! - Directory navigation
//! - File creation, deletion, and modification
//! - Integration with VFS v2 architecture
//! - Block device compatibility
//!
//! ## Architecture
//!
//! The ext2 implementation consists of:
//! - `Ext2FileSystem`: Main filesystem implementation
//! - `Ext2Node`: VFS node implementation for files and directories
//! - `Ext2Driver`: Filesystem driver for registration
//! - Data structures for ext2 format (superblock, inode, directory entries, etc.)

use crate::shield::access::InodeAccess;

use crate::sync::counter::SaturatingCounter;
use crate::sync::{IrqRwSpinLock, IrqSpinLock, Mutex};
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use core::{any::Any, mem};
use hashbrown::HashMap;

use crate::{
    DeviceManager,
    device::block::BlockDevice,
    driver_initcall,
    fs::{
        FileObject, FileSystemError, FileSystemErrorKind, FileType, SocketFileInfo,
        get_fs_driver_manager, params::FileSystemParams,
    },
    profile_scope,
    task::mytask,
};

use super::super::{
    core::{DirectoryEntryInternal, FileSystemId, FileSystemOperations, VfsNode},
    manager::get_global_vfs_manager,
};

pub mod driver;
pub mod node;
pub mod structures;

#[cfg(test)]
pub mod tests;

#[cfg(test)]
pub mod char_device_tests;

pub use driver::Ext2Driver;
pub use node::{Ext2CharDeviceFileObject, Ext2DirectoryObject, Ext2FileObject, Ext2Node};
pub use structures::*;

/// Current Unix time representable by an ext2 timestamp, if an RTC is available.
fn current_timestamp() -> Option<u32> {
    crate::time::system_time_s().map(|seconds| seconds.min(u32::MAX as u64) as u32)
}

/// ext2 filesystem parameters for mount options
///
/// This struct holds the parameters parsed from mount option strings
/// and provides the interface for creating ext2 filesystems.
#[derive(Debug, Clone)]
pub struct Ext2Params {
    /// Device file path (e.g., "/dev/vda")
    pub device_path: Option<String>,
    /// Block device ID (if resolved)
    pub device_id: Option<usize>,
    /// Mount options
    pub options: BTreeMap<String, String>,
}

impl Ext2Params {
    /// Create new empty parameters
    pub fn new() -> Self {
        Self {
            device_path: None,
            device_id: None,
            options: BTreeMap::new(),
        }
    }

    /// Parse parameters from option string
    ///
    /// Expected format: "device=/dev/vda,rw,sync"
    /// or: "device=/dev/vda,ro"
    pub fn from_option_string(options: &str) -> Result<Self, FileSystemError> {
        let mut params = Self::new();

        for option in options.split(',') {
            let option = option.trim();
            if option.is_empty() {
                continue;
            }

            if let Some((key, value)) = option.split_once('=') {
                match key {
                    "device" => {
                        params.device_path = Some(value.to_string());
                    }
                    _ => {
                        params.options.insert(key.to_string(), value.to_string());
                    }
                }
            } else {
                // Boolean options like "rw", "ro", "sync"
                params
                    .options
                    .insert(option.to_string(), "true".to_string());
            }
        }

        if params.device_path.is_none() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Device path is required for ext2 filesystem",
            ));
        }

        Ok(params)
    }

    /// Resolve device path to device ID
    pub fn resolve_device(&mut self) -> Result<(), FileSystemError> {
        if let Some(device_path) = &self.device_path {
            // Get VFS manager from current task or use global one
            let vfs_manager = {
                if let Some(task) = mytask() {
                    task.vfs
                        .read()
                        .as_ref()
                        .cloned()
                        .unwrap_or_else(|| get_global_vfs_manager())
                } else {
                    get_global_vfs_manager()
                }
            };

            // Use VFS to resolve device file path to device ID
            let (entry, _mount_point) = vfs_manager.resolve_path(device_path).map_err(|e| {
                FileSystemError::new(
                    FileSystemErrorKind::DeviceError,
                    format!("Failed to resolve device path '{}': {:?}", device_path, e),
                )
            })?;

            // Get node from entry and then metadata
            let node = entry.node();
            let metadata = node.metadata().map_err(|e| {
                FileSystemError::new(
                    FileSystemErrorKind::DeviceError,
                    format!("Failed to get device metadata: {:?}", e),
                )
            })?;

            // Extract device ID from metadata
            if let FileType::BlockDevice(device_info) = metadata.file_type {
                self.device_id = Some(device_info.device_id);
                Ok(())
            } else {
                Err(FileSystemError::new(
                    FileSystemErrorKind::DeviceError,
                    format!("'{}' is not a block device", device_path),
                ))
            }
        } else {
            Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "No device path specified",
            ))
        }
    }

    /// Get the resolved device ID
    pub fn get_device_id(&self) -> Option<usize> {
        self.device_id
    }

    /// Get a specific option value
    pub fn get_option(&self, key: &str) -> Option<&String> {
        self.options.get(key)
    }

    /// Check if filesystem should be mounted read-only
    pub fn is_readonly(&self) -> bool {
        self.options.get("ro").is_some()
            || (self.options.get("rw").is_none() && self.options.get("ro").is_none())
    }

    /// Create ext2 filesystem from these parameters
    pub fn create_filesystem(&mut self) -> Result<Arc<Ext2FileSystem>, FileSystemError> {
        // crate::println!("[EXT2] Creating filesystem from parameters");

        // First resolve device path to device_id if not already resolved
        if self.device_id.is_none() {
            // crate::println!("[EXT2] Resolving device path: {:?}", self.device_path);
            self.resolve_device()?;
        }

        // Get device_id (should be resolved by now)
        let device_id = self.device_id.ok_or_else(|| {
            // crate::println!("[EXT2] Error: Device ID not resolved");
            FileSystemError::new(FileSystemErrorKind::DeviceError, "Device ID not resolved")
        })?;

        // crate::println!("[EXT2] Using device ID: {}", device_id);

        // Get device from DeviceManager
        let device = DeviceManager::get_manager()
            .get_device(device_id)
            .ok_or_else(|| {
                // crate::println!("[EXT2] Error: Device with ID {} not found", device_id);
                FileSystemError::new(
                    FileSystemErrorKind::DeviceError,
                    format!("Device with ID {} not found", device_id),
                )
            })?;

        // crate::println!("[EXT2] Found device, converting to block device");

        // Convert to block device using the new into_block_device() method
        let block_device = device.into_block_device().ok_or_else(|| {
            // crate::println!("[EXT2] Error: Device is not a block device");
            FileSystemError::new(
                FileSystemErrorKind::DeviceError,
                "Device is not a block device",
            )
        })?;

        // crate::println!("[EXT2] Successfully converted to block device, creating filesystem");

        // Create ext2 filesystem using existing method
        Ext2FileSystem::new(block_device)
    }
}
impl FileSystemParams for Ext2Params {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn to_string_map(&self) -> BTreeMap<String, String> {
        let mut map = self.options.clone();
        if let Some(device_path) = &self.device_path {
            map.insert("device".to_string(), device_path.clone());
        }
        map
    }

    fn from_string_map(map: &BTreeMap<String, String>) -> Result<Self, String> {
        let mut params = Ext2Params::new();

        for (key, value) in map {
            match key.as_str() {
                "device" => {
                    params.device_path = Some(value.clone());
                }
                _ => {
                    params.options.insert(key.clone(), value.clone());
                }
            }
        }

        if params.device_path.is_none() {
            return Err("Device path is required for ext2 filesystem".to_string());
        }

        Ok(params)
    }
}

/// ext2 Filesystem implementation
///
/// This struct implements an ext2 filesystem that can be mounted on block devices.
/// It maintains the block device reference and provides filesystem operations
/// through the VFS v2 interface.
pub struct Ext2FileSystem {
    /// Unique filesystem identifier
    fs_id: FileSystemId,
    /// Reference to the underlying block device
    block_device: Arc<dyn BlockDevice>,
    /// Superblock information (heap allocated to avoid stack overflow)
    superblock: Box<Ext2Superblock>,
    /// Block size in bytes
    block_size: u32,
    /// Root directory inode
    root_inode: u32,
    /// Root directory node
    root: IrqRwSpinLock<Arc<Ext2Node>>,
    /// Filesystem name
    name: String,
    /// Next file ID generator
    next_file_id: IrqSpinLock<u64>,
    /// LRU cached inodes
    inode_cache: IrqRwSpinLock<InodeLruCache>,
    inode_labels: IrqSpinLock<BTreeMap<u32, Arc<crate::shield::file::Labels>>>,
    /// LRU cached blocks
    block_cache: IrqRwSpinLock<BlockLruCache>,
    /// Per-inode locks serialize directory mutations and regular-file writes,
    /// size/timestamp publication, truncation, and writeback across open handles.
    inode_locks: IrqRwSpinLock<BTreeMap<u32, Arc<Mutex<()>>>>,
    /// Per-inode-table-block locks serialize whole-block read-modify-write.
    /// Inodes in the same table block share this lock even though their
    /// narrower per-inode locks are independent.
    inode_table_block_locks: IrqRwSpinLock<BTreeMap<u64, Arc<Mutex<()>>>>,
    /// Live nodes and open descriptions across aliases and mount namespaces.
    /// Their scalar guards prevent reuse of an unlinked inode while a fd, cwd,
    /// mapping, or retained directory entry can still access it.
    open_inodes: Arc<IrqSpinLock<BTreeMap<u32, usize>>>,
    unlinked_inodes: IrqSpinLock<BTreeMap<u32, ()>>,
    reclaim_lock: Mutex<()>,
    #[cfg(test)]
    before_write_publish: IrqSpinLock<Option<fn(&Ext2FileSystem, u32, usize)>>,
    #[cfg(test)]
    before_inode_table_write: IrqSpinLock<Option<fn(&Ext2FileSystem, u64)>>,
    /// Global lock to serialize block allocation operations
    allocation_lock: Mutex<()>,
}

/// Pins a node or open description (dup shares the same object). Drop performs
/// no disk I/O: final reclamation runs before subsequent inode allocation.
#[derive(Debug)]
pub(super) struct Ext2OpenGuard {
    inode: u32,
    counts: Arc<IrqSpinLock<BTreeMap<u32, usize>>>,
}

impl Drop for Ext2OpenGuard {
    fn drop(&mut self) {
        let mut counts = self.counts.lock();
        if let Some(count) = counts.get_mut(&self.inode) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.inode);
            }
        }
    }
}

/// One decoded external EA entry. `name` is the suffix stored after
/// `name_index`, matching the on-disk ordering used by Linux ext2.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Ext2XattrRecord {
    name_index: u8,
    name: Vec<u8>,
    value: Vec<u8>,
}

struct Ext2XattrBlock {
    number: u32,
    header: Ext2XattrHeader,
    records: Vec<Ext2XattrRecord>,
    data: Vec<u8>,
}

/// Decoded inode-body EA storage. `data` is the complete variable-length
/// inode record, including fields outside the packed 128-byte `Ext2Inode`.
struct Ext2InodeXattrBody {
    data: Vec<u8>,
    body_offset: usize,
    records: Vec<Ext2XattrRecord>,
}

impl Ext2XattrRecord {
    fn key(&self) -> (u8, &[u8]) {
        (self.name_index, self.name.as_slice())
    }

    fn on_disk_order(&self) -> (u8, usize, &[u8]) {
        (self.name_index, self.name.len(), self.name.as_slice())
    }
}

/// Node in doubly-linked list for O(1) LRU operations for inodes
#[derive(Debug)]
struct InodeLruNode {
    inode_num: u32,
    inode: Ext2Inode,
    access_count: SaturatingCounter,
}

/// O(1) LRU cache implementation for inodes using HashMap + doubly-linked list
struct InodeLruCache {
    /// Map from inode number to node ID
    map: HashMap<u32, NodeId>,
    /// Storage for all nodes
    nodes: HashMap<NodeId, InodeLruNode>,
    /// Next available node ID
    next_id: NodeId,
    /// Maximum cache size
    max_size: usize,
}

impl InodeLruCache {
    fn new(max_size: usize) -> Self {
        Self {
            map: HashMap::new(),
            nodes: HashMap::new(),
            next_id: 0,
            max_size,
        }
    }

    /// O(1) get operation with LRU update
    /// O(1) lookup with a synchronized frequency update (no list mutation).
    /// Safe to call through a shared (`&self`) reference.
    fn get(&self, inode_num: u32) -> Option<Ext2Inode> {
        if let Some(&node_id) = self.map.get(&inode_num) {
            if let Some(node) = self.nodes.get(&node_id) {
                node.access_count.add(1);
                return Some(node.inode.clone());
            }
            None
        } else {
            None
        }
    }

    /// O(n) eviction of the node with the lowest access count.
    /// Called only on insert when the cache is full.
    fn evict_lru(&mut self) {
        if let Some((&lru_id, _)) = self
            .nodes
            .iter()
            .min_by_key(|(_, node)| node.access_count.snapshot())
        {
            if let Some(node) = self.nodes.remove(&lru_id) {
                self.map.remove(&node.inode_num);
            }
        }
    }

    /// Remove and insert with access-count-based eviction.
    fn remove(&mut self, inode_num: u32) {
        if let Some(&node_id) = self.map.get(&inode_num) {
            self.nodes.remove(&node_id);
            // Return copy of inode
            self.map.remove(&inode_num);
        }
    }

    /// O(1) insert operation with LRU eviction
    fn insert(&mut self, inode_num: u32, inode: Ext2Inode) {
        // If already exists, update and move to head - O(1)
        if let Some(&node_id) = self.map.get(&inode_num) {
            if let Some(node) = self.nodes.get_mut(&node_id) {
                node.inode = inode;
                node.access_count.add(1);
            }
            return;
        }

        // If cache is full, remove LRU (tail) item - O(1)
        if self.nodes.len() >= self.max_size {
            self.evict_lru();
        }

        // Create new node and add to head - O(1)
        let new_node_id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);

        let new_node = InodeLruNode {
            inode_num,
            inode,
            access_count: SaturatingCounter::new(1),
        };

        self.nodes.insert(new_node_id, new_node);
        self.map.insert(inode_num, new_node_id);
    }

    fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Get cache statistics for debugging and performance analysis
    fn get_stats(&self) -> (u64, u64, usize) {
        (0, 0, self.nodes.len())
    }

    /// Print cache statistics
    fn print_stats(&self, cache_name: &str) {
        crate::println!(
            "[ext2] {} Cache Stats: size={}",
            cache_name,
            self.nodes.len(),
        );
    }
}

/// Node ID type for the LRU cache
type NodeId = u32;

/// Node in doubly-linked list for O(1) LRU operations
#[derive(Debug)]
struct LruNode {
    block_num: u64,
    data: Vec<u8>,
    access_count: SaturatingCounter,
}

/// O(1) LRU cache implementation using HashMap + doubly-linked list
/// This implementation uses indices instead of raw pointers to be thread-safe
struct BlockLruCache {
    /// Map from block number to node ID
    map: HashMap<u64, NodeId>,
    /// Storage for all nodes
    nodes: HashMap<NodeId, LruNode>,
    /// Next available node ID
    next_id: NodeId,
    /// Maximum cache size
    max_size: usize,
}

impl BlockLruCache {
    fn new(max_size: usize) -> Self {
        Self {
            map: HashMap::new(),
            nodes: HashMap::new(),
            next_id: 0,
            max_size,
        }
    }

    /// O(1) lookup with a synchronized frequency update (no list mutation).
    /// Safe to call through a shared (`&self`) reference.
    fn get(&self, block_num: u64) -> Option<Vec<u8>> {
        if let Some(&node_id) = self.map.get(&block_num) {
            if let Some(node) = self.nodes.get(&node_id) {
                node.access_count.add(1);
                return Some(node.data.clone());
            }
            None
        } else {
            None
        }
    }

    /// O(n) eviction of the node with the lowest access count.
    /// Called only on insert when the cache is full.
    fn evict_lru(&mut self) {
        if let Some((&lru_id, _)) = self
            .nodes
            .iter()
            .min_by_key(|(_, node)| node.access_count.snapshot())
        {
            if let Some(node) = self.nodes.remove(&lru_id) {
                self.map.remove(&node.block_num);
            }
        }
    }

    fn remove(&mut self, block_num: u64) {
        if let Some(&node_id) = self.map.get(&block_num) {
            self.nodes.remove(&node_id);
            // Return cloned data
            self.map.remove(&block_num);
        }
    }

    fn insert(&mut self, block_num: u64, block_data: Vec<u8>) {
        // If already exists, update and move to head
        if let Some(&existing_id) = self.map.get(&block_num) {
            if let Some(existing_node) = self.nodes.get_mut(&existing_id) {
                existing_node.data = block_data;
                existing_node.access_count.add(1);
            }
            return;
        }

        // If cache is full, remove LRU (tail) item
        if self.nodes.len() >= self.max_size {
            self.evict_lru();
        }

        // Create new node
        let node_id = self.next_id;
        self.next_id += 1;

        let new_node = LruNode {
            block_num,
            data: block_data,
            access_count: SaturatingCounter::new(1),
        };

        // Insert into data structures
        self.nodes.insert(node_id, new_node);
        self.map.insert(block_num, node_id);
    }

    fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Get cache statistics for debugging and performance analysis
    fn get_stats(&self) -> (u64, u64, usize) {
        (0, 0, self.nodes.len())
    }

    /// Print cache statistics
    fn print_stats(&self, cache_name: &str) {
        crate::println!(
            "[ext2] {} Cache Stats: size={}",
            cache_name,
            self.nodes.len(),
        );
    }
}

impl Ext2FileSystem {
    /// Create a new ext2 filesystem from a block device
    pub fn new(block_device: Arc<dyn BlockDevice>) -> Result<Arc<Self>, FileSystemError> {
        // Read the superblock from sectors 2-3 (block 1, since each block is 1024 bytes = 2 sectors)
        let request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Read,
            sector: 2,       // Start at sector 2 (block 1)
            sector_count: 2, // Read 2 sectors (1024 bytes)
            head: 0,
            cylinder: 0,
            buffer: vec![0u8; 1024],
        });

        let results = block_device.submit_requests(vec![request]);

        let superblock_data = if let Some(result) = results.first() {
            match &result.result {
                Ok(_) => result.request.buffer.clone(),
                Err(_) => {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to read ext2 superblock",
                    ));
                }
            }
        } else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No result from block device read",
            ));
        };

        // Parse superblock and move to heap to avoid stack overflow
        let superblock = Ext2Superblock::from_bytes_boxed(&superblock_data)?;
        if u32::from_le(superblock.creator_os) != 0 {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Unsupported ext2 ownership format",
            ));
        }

        let block_size = superblock.get_block_size();
        let root_inode = EXT2_ROOT_INO;

        // Create root node
        let root = Ext2Node::new(
            root_inode,
            FileType::Directory,
            1, // Root node ID is 1
        );

        let fs = Arc::new(Self {
            fs_id: FileSystemId::new(),
            block_device,
            superblock,
            block_size,
            root_inode,
            root: IrqRwSpinLock::new(Arc::new(root)),
            name: "ext2".to_string(),
            next_file_id: IrqSpinLock::new(2), // Start from 2, root is 1
            inode_cache: IrqRwSpinLock::new(InodeLruCache::new(8192)),
            inode_labels: IrqSpinLock::new(BTreeMap::new()),
            block_cache: IrqRwSpinLock::new(BlockLruCache::new(8192)),
            inode_locks: IrqRwSpinLock::new(BTreeMap::new()),
            inode_table_block_locks: IrqRwSpinLock::new(BTreeMap::new()),
            open_inodes: Arc::new(IrqSpinLock::new(BTreeMap::new())),
            unlinked_inodes: IrqSpinLock::new(BTreeMap::new()),
            reclaim_lock: Mutex::new(()),
            #[cfg(test)]
            before_write_publish: IrqSpinLock::new(None),
            #[cfg(test)]
            before_inode_table_write: IrqSpinLock::new(None),
            allocation_lock: Mutex::new(()),
        });

        // Set filesystem reference in root node
        let fs_weak = Arc::downgrade(&(fs.clone() as Arc<dyn FileSystemOperations>));
        fs.root.read().set_filesystem(fs_weak);

        Ok(fs)
    }

    /// Create a new ext2 filesystem from a device ID using the new Device trait methods
    pub fn new_from_device_id(device_id: usize) -> Result<Arc<Self>, FileSystemError> {
        // Get device from DeviceManager
        let device = DeviceManager::get_manager()
            .get_device(device_id)
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::DeviceError,
                    format!("Device with ID {} not found", device_id),
                )
            })?;

        // Convert to block device using the new into_block_device method
        let block_device = device.into_block_device().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::DeviceError,
                format!("Device with ID {} is not a block device", device_id),
            )
        })?;

        // Create ext2 filesystem with the block device
        Self::new(block_device)
    }

    /// Create a new ext2 filesystem from parameters
    pub fn new_from_params(params: &Ext2Params) -> Result<Arc<Self>, FileSystemError> {
        if let Some(device_id) = params.get_device_id() {
            Self::new_from_device_id(device_id)
        } else {
            Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Device ID not resolved in parameters",
            ))
        }
    }

    /// Caller holds this inode's operation lock. The token is released only
    /// after final close writeback; separate aliases share this inode key.
    fn labels_for_inode(&self, inode: u32) -> Arc<crate::shield::file::Labels> {
        self.inode_labels
            .lock()
            .entry(inode)
            .or_insert_with(crate::shield::file::Labels::new)
            .clone()
    }
    /// The parent operation lock must cover reading its directory entry through
    /// pinning the child. Otherwise unlink can reclaim/reuse that inode between
    /// name lookup and Ext2Node::set_filesystem acquiring its retained identity.
    fn lookup_locked(
        &self,
        ext2_parent: &Ext2Node,
        name: &str,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        // Read parent inode
        let parent_inode = self.read_inode(ext2_parent.inode_number())?;

        // Ensure parent is a directory
        if parent_inode.mode & EXT2_S_IFMT != EXT2_S_IFDIR {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Parent is not a directory",
            ));
        }

        // Read directory entries
        let entries = self.read_directory_entries(&parent_inode)?;

        // Find the requested entry
        for entry in entries {
            let entry_name = entry.name_str()?;
            if entry_name == name {
                // Read the inode for this entry
                let child_inode = self.read_inode(entry.entry.inode)?;

                // Use file_type_from_inode to get the correct file type including device files
                let file_type = self.file_type_from_inode(&child_inode, entry.entry.inode)?;

                // Use inode number as stable file_id for page cache identity
                let file_id = entry.entry.inode as u64;

                // Create new node
                let node = Ext2Node::new(entry.entry.inode, file_type, file_id);

                // Set filesystem reference from parent
                if let Some(fs_ref) = ext2_parent.filesystem() {
                    node.set_filesystem(fs_ref);
                }

                return Ok(Arc::new(node));
            }
        }

        Err(FileSystemError::new(
            FileSystemErrorKind::NotFound,
            "File not found",
        ))
    }

    fn pin_open_inode(&self, inode: u32) -> Ext2OpenGuard {
        *self.open_inodes.lock().entry(inode).or_insert(0) += 1;
        Ext2OpenGuard {
            inode,
            counts: self.open_inodes.clone(),
        }
    }

    /// Reclaim detached inodes only after every node and open description is
    /// gone. Run in an I/O-capable context, never from a guard's final drop.
    fn reclaim_unlinked_inodes(&self) -> Result<(), FileSystemError> {
        let _reclaim_guard = self.reclaim_lock.lock();
        let pending: Vec<u32> = self.unlinked_inodes.lock().keys().copied().collect();
        for inode_number in pending {
            if self.open_inodes.lock().contains_key(&inode_number) {
                continue;
            }
            let inode_lock = self.get_inode_lock(inode_number);
            let _guard = inode_lock.lock();
            if self.open_inodes.lock().contains_key(&inode_number) {
                continue;
            }
            // A failed unlink publication must not reclaim a still-linked inode.
            if self.read_inode(inode_number)?.get_links_count() != 0 {
                continue;
            }
            use crate::fs::vfs_v2::cache::CacheId;
            use crate::mem::page_cache::PageCacheManager;
            let cache_id = CacheId::new((self.fs_id().get() << 32) | inode_number as u64);
            PageCacheManager::global().invalidate(cache_id);
            self.free_inode(inode_number)?;
            self.unlinked_inodes.lock().remove(&inode_number);
        }
        Ok(())
    }

    fn get_inode_lock(&self, inode_num: u32) -> Arc<Mutex<()>> {
        let mut locks = self.inode_locks.write();
        locks
            .entry(inode_num)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn get_inode_table_block_lock(&self, block: u64) -> Arc<Mutex<()>> {
        let mut locks = self.inode_table_block_locks.write();
        locks
            .entry(block)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    #[cfg(test)]
    fn observe_pending_write(&self, inode_num: u32, write_end: usize) {
        let observer = *self.before_write_publish.lock();
        if let Some(observer) = observer {
            observer(self, inode_num, write_end);
        }
    }

    #[cfg(test)]
    fn observe_inode_table_write(&self, block: u64) {
        let observer = *self.before_inode_table_write.lock();
        if let Some(observer) = observer {
            observer(self, block);
        }
    }

    /// Execute a closure while holding the allocation lock.
    /// This ensures bitmap read-modify-write operations are atomic.
    /// The lock must permit sleeping while metadata is read or written.
    #[inline]
    fn with_allocation_lock<F, T>(&self, f: F) -> T
    where
        F: FnOnce() -> T,
    {
        let _guard = self.allocation_lock.lock();
        f()
    }

    fn xattr_error(error: FileSystemError) -> crate::fs::vfs_v2::xattr::Error {
        use crate::fs::vfs_v2::xattr::Error as XattrError;
        match error.kind {
            FileSystemErrorKind::NotFound => XattrError::Missing,
            FileSystemErrorKind::NoSpace | FileSystemErrorKind::ValueOverflow => {
                XattrError::NoSpace
            }
            FileSystemErrorKind::PermissionDenied => XattrError::PermissionDenied,
            FileSystemErrorKind::IoError | FileSystemErrorKind::DeviceError => XattrError::Io,
            _ => XattrError::Unsupported,
        }
    }

    /// Split a VFS xattr name into the Linux ext2 index and on-disk suffix.
    /// Index zero is the format's opaque-name representation.
    fn xattr_name_parts(name: &[u8]) -> Result<(u8, &[u8]), crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::{self, Error};
        if name.is_empty() || name.len() > xattr::MAX_NAME || name.contains(&0) {
            return Err(Error::InvalidName);
        }

        if name == b"system.posix_acl_access" {
            Ok((EXT2_XATTR_INDEX_POSIX_ACL_ACCESS, &name[name.len()..]))
        } else if name == b"system.posix_acl_default" {
            Ok((EXT2_XATTR_INDEX_POSIX_ACL_DEFAULT, &name[name.len()..]))
        } else if let Some(suffix) = name.strip_prefix(b"user.") {
            if suffix.is_empty() {
                Err(Error::InvalidName)
            } else {
                Ok((EXT2_XATTR_INDEX_USER, suffix))
            }
        } else if let Some(suffix) = name.strip_prefix(b"trusted.") {
            if suffix.is_empty() {
                Err(Error::InvalidName)
            } else {
                Ok((EXT2_XATTR_INDEX_TRUSTED, suffix))
            }
        } else if let Some(suffix) = name.strip_prefix(b"security.") {
            if suffix.is_empty() {
                Err(Error::InvalidName)
            } else {
                Ok((EXT2_XATTR_INDEX_SECURITY, suffix))
            }
        } else if let Some(suffix) = name.strip_prefix(b"system.") {
            if suffix.is_empty() {
                Err(Error::InvalidName)
            } else {
                Ok((EXT2_XATTR_INDEX_SYSTEM, suffix))
            }
        } else {
            Ok((0, name))
        }
    }

    fn xattr_name_from_parts(
        name_index: u8,
        name: &[u8],
    ) -> Result<Vec<u8>, crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::{self, Error};
        let prefix: &[u8] = match name_index {
            0 => {
                return if name.is_empty() {
                    Err(Error::Unsupported)
                } else {
                    Ok(name.to_vec())
                };
            }
            EXT2_XATTR_INDEX_USER => b"user.",
            EXT2_XATTR_INDEX_POSIX_ACL_ACCESS | EXT2_XATTR_INDEX_POSIX_ACL_DEFAULT => {
                if !name.is_empty() {
                    return Err(Error::Unsupported);
                }
                let full = if name_index == EXT2_XATTR_INDEX_POSIX_ACL_ACCESS {
                    b"system.posix_acl_access".as_slice()
                } else {
                    b"system.posix_acl_default".as_slice()
                };
                return Ok(full.to_vec());
            }
            EXT2_XATTR_INDEX_TRUSTED => b"trusted.",
            EXT2_XATTR_INDEX_SECURITY => b"security.",
            EXT2_XATTR_INDEX_SYSTEM => b"system.",
            _ => return Err(Error::Unsupported),
        };
        let total = prefix
            .len()
            .checked_add(name.len())
            .ok_or(Error::Unsupported)?;
        if name.is_empty() || total > xattr::MAX_NAME {
            return Err(Error::Unsupported);
        }
        let mut full = Vec::with_capacity(total);
        full.extend_from_slice(prefix);
        full.extend_from_slice(name);
        Ok(full)
    }

    fn xattr_header_valid(header: &Ext2XattrHeader) -> bool {
        u32::from_le(header.magic) == EXT2_XATTR_MAGIC
            && u32::from_le(header.blocks) == 1
            && header.refcount() != 0
            && header.refcount() <= EXT2_XATTR_REFCOUNT_MAX
    }

    fn xattr_entry_hash(record: &Ext2XattrRecord) -> u32 {
        let mut hash = 0u32;
        for byte in &record.name {
            hash = hash.rotate_left(5) ^ u32::from(*byte);
        }
        for chunk in record.value.chunks(4) {
            let mut word = [0u8; 4];
            word[..chunk.len()].copy_from_slice(chunk);
            hash = hash.rotate_left(16) ^ u32::from_le_bytes(word);
        }
        hash
    }

    /// Decode a complete EA block. Any malformed header, entry, namespace,
    /// ordering, name, or value range is rejected as unsupported.
    fn decode_xattr_block(
        &self,
        data: &[u8],
    ) -> Result<(Ext2XattrHeader, Vec<Ext2XattrRecord>), crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        if data.len() != self.block_size as usize {
            return Err(Error::Io);
        }
        let header = Ext2XattrHeader::from_bytes(data).map_err(Self::xattr_error)?;
        if !Self::xattr_header_valid(&header) {
            return Err(Error::Io);
        }

        let mut cursor = EXT2_XATTR_HEADER_SIZE;
        let entries_end = data.len().checked_sub(4).ok_or(Error::Io)?;
        let mut raw_entries = Vec::new();
        loop {
            let marker_end = cursor.checked_add(4).ok_or(Error::Io)?;
            if marker_end > data.len() {
                return Err(Error::Io);
            }
            if data[cursor..marker_end].iter().all(|byte| *byte == 0) {
                break;
            }
            let entry = Ext2XattrEntry::from_bytes(&data[cursor..]).map_err(Self::xattr_error)?;
            let name_len = entry.name_len as usize;
            let entry_len = ext2_xattr_entry_len(name_len).ok_or(Error::Io)?;
            let next = cursor.checked_add(entry_len).ok_or(Error::Io)?;
            if next > entries_end {
                return Err(Error::Io);
            }
            let name_start = cursor.checked_add(EXT2_XATTR_ENTRY_SIZE).ok_or(Error::Io)?;
            let name_end = name_start.checked_add(name_len).ok_or(Error::Io)?;
            if name_end > next {
                return Err(Error::Io);
            }
            if u32::from_le(entry.value_block) != 0 {
                return Err(Error::Io);
            }
            raw_entries.push((
                entry.name_index,
                data[name_start..name_end].to_vec(),
                u16::from_le(entry.value_offs) as usize,
                u32::from_le(entry.value_size),
            ));
            cursor = next;
        }

        let terminator_end = cursor.checked_add(4).ok_or(Error::Io)?;
        let mut previous_key: Option<(u8, usize, Vec<u8>)> = None;
        let mut full_names = BTreeMap::new();
        let mut value_ranges = Vec::new();
        let mut records = Vec::with_capacity(raw_entries.len());
        for (name_index, name, value_offset, value_size) in raw_entries {
            let key = (name_index, name.len(), name.clone());
            if previous_key
                .as_ref()
                .is_some_and(|previous| previous >= &key)
            {
                return Err(Error::Io);
            }
            previous_key = Some(key);

            let full_name = Self::xattr_name_from_parts(name_index, &name)?;
            if full_names.insert(full_name, ()).is_some() {
                return Err(Error::Io);
            }

            let size = usize::try_from(value_size).map_err(|_| Error::Io)?;
            if size > data.len() {
                return Err(Error::Io);
            }
            let value = if size == 0 {
                if value_offset != 0 {
                    return Err(Error::Io);
                }
                Vec::new()
            } else {
                let value_end = value_offset.checked_add(size).ok_or(Error::Io)?;
                let padded_len = ext2_xattr_value_len(size).ok_or(Error::Io)?;
                let padded_end = value_offset.checked_add(padded_len).ok_or(Error::Io)?;
                if value_offset < terminator_end
                    || value_end > data.len()
                    || padded_end > data.len()
                {
                    return Err(Error::Io);
                }
                if value_ranges
                    .iter()
                    .any(|&(start, end): &(usize, usize)| value_offset < end && start < padded_end)
                {
                    return Err(Error::Io);
                }
                value_ranges.push((value_offset, padded_end));
                data[value_offset..value_end].to_vec()
            };
            records.push(Ext2XattrRecord {
                name_index,
                name,
                value,
            });
        }

        Ok((header, records))
    }

    /// Encode one canonical external EA block. The caller supplies only
    /// decoded records; entries and values are always rebuilt within bounds.
    fn encode_xattr_block(
        &self,
        records: &[Ext2XattrRecord],
    ) -> Result<Vec<u8>, crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        if records.is_empty() {
            return Err(Error::Missing);
        }
        let mut records = records.to_vec();
        records.sort_by(|left, right| left.on_disk_order().cmp(&right.on_disk_order()));
        for pair in records.windows(2) {
            if pair[0].on_disk_order() >= pair[1].on_disk_order() {
                return Err(Error::Unsupported);
            }
        }

        let mut names = BTreeMap::new();
        for record in &records {
            let full = Self::xattr_name_from_parts(record.name_index, &record.name)?;
            if names.insert(full, ()).is_some() {
                return Err(Error::Unsupported);
            }
        }

        let entries_limit = self.block_size.checked_sub(4).ok_or(Error::Unsupported)? as usize;
        let mut cursor = EXT2_XATTR_HEADER_SIZE;
        let mut positions = Vec::with_capacity(records.len());
        for record in &records {
            let entry_len = ext2_xattr_entry_len(record.name.len()).ok_or(Error::NoSpace)?;
            let next = cursor.checked_add(entry_len).ok_or(Error::NoSpace)?;
            if next > entries_limit {
                return Err(Error::NoSpace);
            }
            positions.push(cursor);
            cursor = next;
        }

        let mut value_end = self.block_size as usize;
        let mut value_offsets = Vec::with_capacity(records.len());
        for record in &records {
            if record.value.is_empty() {
                value_offsets.push(0usize);
                continue;
            }
            let padded_len = ext2_xattr_value_len(record.value.len()).ok_or(Error::NoSpace)?;
            value_end = value_end.checked_sub(padded_len).ok_or(Error::NoSpace)?;
            if value_end < cursor + 4 {
                return Err(Error::NoSpace);
            }
            value_offsets.push(value_end);
        }

        let mut data = vec![0u8; self.block_size as usize];
        data[0..4].copy_from_slice(&EXT2_XATTR_MAGIC.to_le_bytes());
        data[4..8].copy_from_slice(&1u32.to_le_bytes());
        data[8..12].copy_from_slice(&1u32.to_le_bytes());

        let mut block_hash = 0u32;
        let mut shareable = true;
        for (record, (&position, &value_offset)) in records
            .iter()
            .zip(positions.iter().zip(value_offsets.iter()))
        {
            let name_end = position + EXT2_XATTR_ENTRY_SIZE + record.name.len();
            data[position] = record.name.len() as u8;
            data[position + 1] = record.name_index;
            let value_offs = u16::try_from(value_offset).map_err(|_| Error::NoSpace)?;
            data[position + 2..position + 4].copy_from_slice(&value_offs.to_le_bytes());
            data[position + 4..position + 8].copy_from_slice(&0u32.to_le_bytes());
            data[position + 8..position + 12]
                .copy_from_slice(&(record.value.len() as u32).to_le_bytes());
            data[position + EXT2_XATTR_ENTRY_SIZE..name_end].copy_from_slice(&record.name);

            let entry_hash = Self::xattr_entry_hash(record);
            data[position + 12..position + 16].copy_from_slice(&entry_hash.to_le_bytes());
            if entry_hash == 0 {
                shareable = false;
            } else if shareable {
                block_hash = block_hash.rotate_left(16) ^ entry_hash;
            }

            if !record.value.is_empty() {
                let value_end = value_offset + record.value.len();
                data[value_offset..value_end].copy_from_slice(&record.value);
            }
        }
        if !shareable {
            block_hash = 0;
        }
        data[12..16].copy_from_slice(&block_hash.to_le_bytes());
        Ok(data)
    }

    /// Decode the optional EA area in the variable-length inode body. Values
    /// in this area are relative to the first entry, immediately after the
    /// four-byte inode-body magic.
    fn decode_inode_xattr_body(
        &self,
        data: Vec<u8>,
    ) -> Result<Ext2InodeXattrBody, crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        if data.len() != self.superblock.get_inode_size() as usize {
            return Err(Error::Io);
        }
        if data.len() < EXT2_GOOD_OLD_INODE_SIZE {
            return Err(Error::Io);
        }
        if data.len() == EXT2_GOOD_OLD_INODE_SIZE {
            return Ok(Ext2InodeXattrBody {
                data,
                body_offset: EXT2_GOOD_OLD_INODE_SIZE,
                records: Vec::new(),
            });
        }

        let extra_isize = u16::from_le_bytes(
            data.get(EXT2_INODE_EXTRA_ISIZE_OFFSET..EXT2_INODE_EXTRA_ISIZE_OFFSET + 2)
                .ok_or(Error::Io)?
                .try_into()
                .map_err(|_| Error::Io)?,
        ) as usize;
        let body_offset = if extra_isize == 0 {
            data.len()
        } else {
            if extra_isize < EXT2_MINIMAL_EXTRA_ISIZE
                || extra_isize % EXT2_XATTR_PAD != 0
                || extra_isize > data.len() - EXT2_GOOD_OLD_INODE_SIZE
            {
                return Err(Error::Io);
            }
            EXT2_GOOD_OLD_INODE_SIZE + extra_isize
        };
        if body_offset == data.len() || body_offset + EXT2_XATTR_IBODY_HEADER_SIZE > data.len() {
            return Ok(Ext2InodeXattrBody {
                data,
                body_offset,
                records: Vec::new(),
            });
        }
        if u32::from_le_bytes(
            data[body_offset..body_offset + EXT2_XATTR_IBODY_HEADER_SIZE]
                .try_into()
                .map_err(|_| Error::Io)?,
        ) != EXT2_XATTR_MAGIC
        {
            return Ok(Ext2InodeXattrBody {
                data,
                body_offset,
                records: Vec::new(),
            });
        }

        let entries_start = body_offset + EXT2_XATTR_IBODY_HEADER_SIZE;
        let entries_end = data.len().checked_sub(EXT2_XATTR_PAD).ok_or(Error::Io)?;
        let mut cursor = entries_start;
        let mut raw_entries = Vec::new();
        loop {
            let marker_end = cursor.checked_add(EXT2_XATTR_PAD).ok_or(Error::Io)?;
            if marker_end > data.len() {
                return Err(Error::Io);
            }
            if data[cursor..marker_end].iter().all(|byte| *byte == 0) {
                break;
            }
            let entry = Ext2XattrEntry::from_bytes(&data[cursor..]).map_err(Self::xattr_error)?;
            let name_len = entry.name_len as usize;
            let entry_len = ext2_xattr_entry_len(name_len).ok_or(Error::Io)?;
            let next = cursor.checked_add(entry_len).ok_or(Error::Io)?;
            if next > entries_end {
                return Err(Error::Io);
            }
            let name_start = cursor.checked_add(EXT2_XATTR_ENTRY_SIZE).ok_or(Error::Io)?;
            let name_end = name_start.checked_add(name_len).ok_or(Error::Io)?;
            if name_end > next {
                return Err(Error::Io);
            }
            if u32::from_le(entry.value_block) != 0 {
                return Err(Error::Unsupported);
            }
            let relative_value_offset = u16::from_le(entry.value_offs) as usize;
            raw_entries.push((
                entry.name_index,
                data[name_start..name_end].to_vec(),
                relative_value_offset,
                u32::from_le(entry.value_size),
            ));
            cursor = next;
        }
        let terminator_end = cursor.checked_add(EXT2_XATTR_PAD).ok_or(Error::Io)?;

        let mut full_names = BTreeMap::new();
        let mut value_ranges = Vec::new();
        let mut records = Vec::with_capacity(raw_entries.len());
        for (name_index, name, relative_value_offset, value_size) in raw_entries {
            // Inode-body entries need not be sorted, unlike external EA blocks.

            let full_name = Self::xattr_name_from_parts(name_index, &name)?;
            if full_names.insert(full_name, ()).is_some() {
                return Err(Error::Io);
            }

            let size = usize::try_from(value_size).map_err(|_| Error::Io)?;
            let value = if size == 0 {
                if relative_value_offset != 0 {
                    return Err(Error::Io);
                }
                Vec::new()
            } else {
                let value_offset = entries_start
                    .checked_add(relative_value_offset)
                    .ok_or(Error::Io)?;
                let value_end = value_offset.checked_add(size).ok_or(Error::Io)?;
                let padded_len = ext2_xattr_value_len(size).ok_or(Error::Io)?;
                let padded_end = value_offset.checked_add(padded_len).ok_or(Error::Io)?;
                if value_offset < terminator_end
                    || value_end > data.len()
                    || padded_end > data.len()
                {
                    return Err(Error::Io);
                }
                if value_ranges
                    .iter()
                    .any(|&(start, end): &(usize, usize)| value_offset < end && start < padded_end)
                {
                    return Err(Error::Io);
                }
                value_ranges.push((value_offset, padded_end));
                data[value_offset..value_end].to_vec()
            };
            records.push(Ext2XattrRecord {
                name_index,
                name,
                value,
            });
        }

        Ok(Ext2InodeXattrBody {
            data,
            body_offset,
            records,
        })
    }

    /// Rebuild the inode-body EA area while retaining in the raw record both
    /// the original 128 bytes and all extra inode fields before the EA body.
    fn encode_inode_xattr_body(
        &self,
        body: &Ext2InodeXattrBody,
        records: &[Ext2XattrRecord],
    ) -> Result<Vec<u8>, crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        if body.body_offset > body.data.len() {
            return Err(Error::Unsupported);
        }
        let mut data = body.data.clone();
        data[body.body_offset..].fill(0);
        if records.is_empty() {
            return Ok(data);
        }
        if body.body_offset == data.len() {
            return Err(Error::NoSpace);
        }

        let mut records = records.to_vec();
        records.sort_by(|left, right| left.on_disk_order().cmp(&right.on_disk_order()));
        for pair in records.windows(2) {
            if pair[0].on_disk_order() >= pair[1].on_disk_order() {
                return Err(Error::Unsupported);
            }
        }
        let mut names = BTreeMap::new();
        for record in &records {
            let full = Self::xattr_name_from_parts(record.name_index, &record.name)?;
            if names.insert(full, ()).is_some() {
                return Err(Error::Unsupported);
            }
        }

        let body_len = data
            .len()
            .checked_sub(body.body_offset)
            .ok_or(Error::NoSpace)?;
        let entries_limit = body_len.checked_sub(EXT2_XATTR_PAD).ok_or(Error::NoSpace)?;
        let mut cursor = EXT2_XATTR_IBODY_HEADER_SIZE;
        let mut positions = Vec::with_capacity(records.len());
        for record in &records {
            let entry_len = ext2_xattr_entry_len(record.name.len()).ok_or(Error::NoSpace)?;
            let next = cursor.checked_add(entry_len).ok_or(Error::NoSpace)?;
            if next > entries_limit {
                return Err(Error::NoSpace);
            }
            positions.push(cursor);
            cursor = next;
        }

        let mut value_end = body_len
            .checked_sub(EXT2_XATTR_IBODY_HEADER_SIZE)
            .ok_or(Error::NoSpace)?;
        let mut value_offsets = Vec::with_capacity(records.len());
        for record in &records {
            if record.value.is_empty() {
                value_offsets.push(0usize);
                continue;
            }
            let padded_len = ext2_xattr_value_len(record.value.len()).ok_or(Error::NoSpace)?;
            value_end = value_end.checked_sub(padded_len).ok_or(Error::NoSpace)?;
            if value_end < cursor + EXT2_XATTR_PAD {
                return Err(Error::NoSpace);
            }
            value_offsets.push(value_end);
        }

        data[body.body_offset..body.body_offset + EXT2_XATTR_IBODY_HEADER_SIZE]
            .copy_from_slice(&EXT2_XATTR_MAGIC.to_le_bytes());
        let entries_start = body.body_offset + EXT2_XATTR_IBODY_HEADER_SIZE;
        for (record, (&position, &value_offset)) in records
            .iter()
            .zip(positions.iter().zip(value_offsets.iter()))
        {
            let absolute_position = body.body_offset + position;
            let name_end = absolute_position + EXT2_XATTR_ENTRY_SIZE + record.name.len();
            data[absolute_position] = record.name.len() as u8;
            data[absolute_position + 1] = record.name_index;
            let value_offs = u16::try_from(value_offset).map_err(|_| Error::NoSpace)?;
            data[absolute_position + 2..absolute_position + 4]
                .copy_from_slice(&value_offs.to_le_bytes());
            data[absolute_position + 4..absolute_position + 8].copy_from_slice(&0u32.to_le_bytes());
            data[absolute_position + 8..absolute_position + 12]
                .copy_from_slice(&(record.value.len() as u32).to_le_bytes());
            data[absolute_position + 12..absolute_position + 16]
                .copy_from_slice(&0u32.to_le_bytes());
            data[absolute_position + EXT2_XATTR_ENTRY_SIZE..name_end].copy_from_slice(&record.name);
            if !record.value.is_empty() {
                let absolute_value = entries_start + value_offset;
                data[absolute_value..absolute_value + record.value.len()]
                    .copy_from_slice(&record.value);
            }
        }
        Ok(data)
    }

    /// External values take precedence only when an identical key is present
    /// in both storage locations with the same value. A differing pair is a
    /// real ambiguity and must never be resolved silently.
    fn merge_inode_and_external_xattrs(
        inline: &[Ext2XattrRecord],
        external: Option<&Ext2XattrBlock>,
    ) -> Result<Vec<Ext2XattrRecord>, crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        let mut records = external
            .map(|block| block.records.clone())
            .unwrap_or_default();
        for record in inline {
            if let Some(existing) = records
                .iter()
                .find(|existing| existing.key() == record.key())
            {
                if existing.value != record.value {
                    return Err(Error::Io);
                }
                continue;
            }
            records.push(record.clone());
        }
        Ok(records)
    }

    fn read_inode_xattr_body(
        &self,
        inode_number: u32,
    ) -> Result<Ext2InodeXattrBody, crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        let inode_size = self.superblock.get_inode_size() as u32;
        if inode_size < EXT2_GOOD_OLD_INODE_SIZE as u32 || inode_size > self.block_size {
            return Err(Error::Io);
        }
        let group = (inode_number - 1) / self.superblock.inodes_per_group;
        let local_inode = (inode_number - 1) % self.superblock.inodes_per_group;
        let bgd = self
            .read_group_descriptor(group)
            .map_err(Self::xattr_error)?;
        let inode_block = bgd.get_inode_table() + (local_inode * inode_size) / self.block_size;
        let inode_offset = (local_inode * inode_size) % self.block_size;
        let block = self
            .read_block_cached(u64::from(inode_block))
            .map_err(Self::xattr_error)?;
        let start = inode_offset as usize;
        let end = start.checked_add(inode_size as usize).ok_or(Error::Io)?;
        let data = block.get(start..end).ok_or(Error::Io)?.to_vec();
        self.decode_inode_xattr_body(data)
    }

    fn read_xattr_block(
        &self,
        inode: &Ext2Inode,
    ) -> Result<Option<Ext2XattrBlock>, crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        let number = inode.get_file_acl();
        if number == 0 {
            return Ok(None);
        }
        if number < self.superblock.get_first_data_block()
            || number >= self.superblock.get_blocks_count()
        {
            return Err(Error::Io);
        }
        let data = self
            .read_block_cached(u64::from(number))
            .map_err(Self::xattr_error)?;
        let (header, records) = self.decode_xattr_block(&data)?;
        Ok(Some(Ext2XattrBlock {
            number,
            header,
            records,
            data,
        }))
    }

    fn get_ext2_xattr(
        &self,
        inode_number: u32,
        name: &[u8],
    ) -> Result<Vec<u8>, crate::fs::vfs_v2::xattr::Error> {
        let inode_lock = self.get_inode_lock(inode_number);
        let _inode_guard = inode_lock.lock();
        let inode = self.read_inode(inode_number).map_err(Self::xattr_error)?;
        self.get_locked_xattr(inode_number, &inode, name)
    }

    fn get_locked_xattr(
        &self,
        inode_number: u32,
        inode: &Ext2Inode,
        name: &[u8],
    ) -> Result<Vec<u8>, crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        let key = Self::xattr_name_parts(name)?;
        let body = self.read_inode_xattr_body(inode_number)?;
        let block = self.read_xattr_block(&inode)?;
        Self::merge_inode_and_external_xattrs(&body.records, block.as_ref())?
            .into_iter()
            .find(|record| record.key() == key)
            .map(|record| record.value)
            .ok_or(Error::Missing)
    }

    fn list_ext2_xattrs(
        &self,
        inode_number: u32,
    ) -> Result<Vec<Vec<u8>>, crate::fs::vfs_v2::xattr::Error> {
        let inode_lock = self.get_inode_lock(inode_number);
        let _inode_guard = inode_lock.lock();
        let inode = self.read_inode(inode_number).map_err(Self::xattr_error)?;
        let body = self.read_inode_xattr_body(inode_number)?;
        let block = self.read_xattr_block(&inode)?;
        Self::merge_inode_and_external_xattrs(&body.records, block.as_ref())?
            .iter()
            .map(|record| Self::xattr_name_from_parts(record.name_index, &record.name))
            .collect()
    }

    fn inode_record_with_xattrs(
        &self,
        inode: &Ext2Inode,
        body: &Ext2InodeXattrBody,
        inline_records: &[Ext2XattrRecord],
    ) -> Result<Vec<u8>, crate::fs::vfs_v2::xattr::Error> {
        let mut data = if inline_records == body.records.as_slice() {
            body.data.clone()
        } else {
            self.encode_inode_xattr_body(body, inline_records)?
        };
        let inode_bytes = unsafe {
            core::slice::from_raw_parts(
                inode as *const Ext2Inode as *const u8,
                mem::size_of::<Ext2Inode>(),
            )
        };
        let prefix = data
            .get_mut(..EXT2_GOOD_OLD_INODE_SIZE)
            .ok_or(crate::fs::vfs_v2::xattr::Error::Io)?;
        if inode_bytes.len() != prefix.len() {
            return Err(crate::fs::vfs_v2::xattr::Error::Io);
        }
        prefix.copy_from_slice(inode_bytes);
        Ok(data)
    }

    /// Commit inline and external EA changes as one inode publication. New
    /// external blocks are written and allocated before the inode points at
    /// them; old blocks are released only after that publication succeeds.
    fn commit_ext2_xattrs(
        &self,
        inode_number: u32,
        mut inode: Ext2Inode,
        body: Ext2InodeXattrBody,
        old_block: Option<Ext2XattrBlock>,
        mut inline_records: Vec<Ext2XattrRecord>,
        external_records: Vec<Ext2XattrRecord>,
    ) -> Result<(), crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        let mut inline_index = 0;
        while inline_index < inline_records.len() {
            let inline = &inline_records[inline_index];
            if let Some(external) = external_records
                .iter()
                .find(|external| external.key() == inline.key())
            {
                if external.value != inline.value {
                    return Err(Error::Io);
                }
                inline_records.remove(inline_index);
            } else {
                inline_index += 1;
            }
        }
        let original_inode_data = body.data.clone();
        let inline_changed = inline_records != body.records;
        let external_changed = old_block
            .as_ref()
            .map(|block| block.records != external_records)
            .unwrap_or(!external_records.is_empty());
        if !inline_changed && !external_changed {
            return Ok(());
        }

        if inline_changed && !inline_records.is_empty() {
            self.ensure_xattr_feature().map_err(Self::xattr_error)?;
        }

        if !external_changed {
            if let Some(now) = current_timestamp() {
                inode.ctime = now.to_le();
            }
            let inode_data = self.inode_record_with_xattrs(&inode, &body, &inline_records)?;
            return self
                .write_inode_record_bytes(inode_number, &inode_data)
                .map_err(Self::xattr_error);
        }

        let encoded_external = if external_records.is_empty() {
            None
        } else {
            Some(self.encode_xattr_block(&external_records)?)
        };

        if let Some(old_block) = old_block {
            if encoded_external.is_none() {
                let sectors = self.block_size / 512;
                inode.blocks = inode
                    .get_blocks()
                    .checked_sub(sectors)
                    .ok_or(Error::Unsupported)?
                    .to_le();
                inode.set_file_acl(0);
            }
            if let Some(now) = current_timestamp() {
                inode.ctime = now.to_le();
            }
            let inode_data = self.inode_record_with_xattrs(&inode, &body, &inline_records)?;

            if encoded_external.is_none() {
                self.write_inode_record_bytes(inode_number, &inode_data)
                    .map_err(Self::xattr_error)?;
                if let Err(error) = self.release_xattr_block_locked(&old_block) {
                    if old_block.header.refcount() > 1 {
                        let _ = self.write_inode_record_bytes(inode_number, &original_inode_data);
                    }
                    return Err(error);
                }
                return Ok(());
            }

            let encoded_external = encoded_external.expect("external data exists");
            if old_block.header.refcount() > 1 {
                let new_number = self.allocate_block_locked().map_err(Self::xattr_error)? as u32;
                if let Err(error) =
                    self.write_block_cached(u64::from(new_number), &encoded_external)
                {
                    self.abandon_allocated_xattr_block(new_number);
                    return Err(Self::xattr_error(error));
                }
                inode.set_file_acl(new_number);
                let inode_data = match self.inode_record_with_xattrs(&inode, &body, &inline_records)
                {
                    Ok(data) => data,
                    Err(error) => {
                        self.abandon_allocated_xattr_block(new_number);
                        return Err(error);
                    }
                };
                if let Err(error) = self.write_inode_record_bytes(inode_number, &inode_data) {
                    self.abandon_allocated_xattr_block(new_number);
                    return Err(Self::xattr_error(error));
                }
                if let Err(error) = self.release_xattr_block_locked(&old_block) {
                    if self
                        .write_inode_record_bytes(inode_number, &original_inode_data)
                        .is_ok()
                    {
                        self.abandon_allocated_xattr_block(new_number);
                    }
                    return Err(error);
                }
                return Ok(());
            }

            if let Err(error) =
                self.write_block_cached(u64::from(old_block.number), &encoded_external)
            {
                return Err(Self::xattr_error(error));
            }
            if let Err(error) = self.write_inode_record_bytes(inode_number, &inode_data) {
                let _ = self.write_block_cached(u64::from(old_block.number), &old_block.data);
                return Err(Self::xattr_error(error));
            }
            return Ok(());
        }

        if let Some(encoded_external) = encoded_external {
            self.ensure_xattr_feature().map_err(Self::xattr_error)?;
            let new_number = self.allocate_block_locked().map_err(Self::xattr_error)? as u32;
            if let Err(error) = self.write_block_cached(u64::from(new_number), &encoded_external) {
                self.abandon_allocated_xattr_block(new_number);
                return Err(Self::xattr_error(error));
            }
            if let Err(error) = self.add_inode_allocated_blocks(&mut inode, 1) {
                self.abandon_allocated_xattr_block(new_number);
                return Err(Self::xattr_error(error));
            }
            inode.set_file_acl(new_number);
            if let Some(now) = current_timestamp() {
                inode.ctime = now.to_le();
            }
            let inode_data = match self.inode_record_with_xattrs(&inode, &body, &inline_records) {
                Ok(data) => data,
                Err(error) => {
                    self.abandon_allocated_xattr_block(new_number);
                    return Err(error);
                }
            };
            if let Err(error) = self.write_inode_record_bytes(inode_number, &inode_data) {
                self.abandon_allocated_xattr_block(new_number);
                return Err(Self::xattr_error(error));
            }
            return Ok(());
        }

        if let Some(now) = current_timestamp() {
            inode.ctime = now.to_le();
        }
        let inode_data = self.inode_record_with_xattrs(&inode, &body, &inline_records)?;
        self.write_inode_record_bytes(inode_number, &inode_data)
            .map_err(Self::xattr_error)
    }

    fn set_ext2_xattr(
        &self,
        inode_number: u32,
        name: &[u8],
        value: &[u8],
        mode: crate::fs::vfs_v2::xattr::SetMode,
    ) -> Result<(), crate::fs::vfs_v2::xattr::Error> {
        self.store_ext2_xattr(inode_number, name, value, mode, false)
    }

    fn store_ext2_xattr(
        &self,
        inode_number: u32,
        name: &[u8],
        value: &[u8],
        mode: crate::fs::vfs_v2::xattr::SetMode,
        unpublished: bool,
    ) -> Result<(), crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::{self, Error, SetMode};
        if value.len() > xattr::MAX_VALUE {
            return Err(Error::TooLarge);
        }
        let (name_index, name_suffix) = Self::xattr_name_parts(name)?;
        let inode_lock = self.get_inode_lock(inode_number);
        let _inode_guard = inode_lock.lock();
        let _allocation_guard = self.allocation_lock.lock();
        let inode = self.read_inode(inode_number).map_err(Self::xattr_error)?;
        if name == scarlet_abi::shield::FILE_ACCESS_ACL {
            if !unpublished {
                self.inode_access(&inode)
                    .check_chmod()
                    .map_err(|_| Error::PermissionDenied)?;
            }
            crate::shield::access::acl_permissions(value, None)?;
        }
        let body = self.read_inode_xattr_body(inode_number)?;
        let old_block = self.read_xattr_block(&inode)?;
        if old_block.is_some() && inode.get_blocks() < self.block_size / 512 {
            return Err(Error::Io);
        }
        let existing = Self::merge_inode_and_external_xattrs(&body.records, old_block.as_ref())?;
        let key = (name_index, name_suffix);
        let exists = existing.iter().any(|record| record.key() == key);
        match (mode, exists) {
            (SetMode::Create, true) => return Err(Error::Exists),
            (SetMode::Replace, false) => return Err(Error::Missing),
            _ => {}
        }

        let mut inline_records = body.records.clone();
        let mut external_records = old_block
            .as_ref()
            .map(|block| block.records.clone())
            .unwrap_or_default();
        let new_record = Ext2XattrRecord {
            name_index,
            name: name_suffix.to_vec(),
            value: value.to_vec(),
        };
        let inline_position = inline_records.iter().position(|record| record.key() == key);
        let external_position = external_records
            .iter()
            .position(|record| record.key() == key);

        if let Some(ext_position) = external_position {
            // External storage is the stable choice when both representations
            // carry the same value. Removing the inline duplicate here also
            // repairs the mixed-storage duplication on the first update.
            if let Some(inline_position) = inline_position {
                inline_records.remove(inline_position);
            }
            external_records[ext_position] = new_record;
        } else if let Some(inline_position) = inline_position {
            inline_records[inline_position] = new_record.clone();
            match self.encode_inode_xattr_body(&body, &inline_records) {
                Ok(_) => {}
                Err(Error::NoSpace) => {
                    inline_records.remove(inline_position);
                    external_records.push(new_record);
                }
                Err(error) => return Err(error),
            }
        } else {
            inline_records.push(new_record.clone());
            match self.encode_inode_xattr_body(&body, &inline_records) {
                Ok(_) => {}
                Err(Error::NoSpace) => {
                    inline_records.pop();
                    external_records.push(new_record);
                }
                Err(error) => return Err(error),
            }
        }
        self.commit_ext2_xattrs(
            inode_number,
            inode,
            body,
            old_block,
            inline_records,
            external_records,
        )
    }

    fn remove_ext2_xattr(
        &self,
        inode_number: u32,
        name: &[u8],
    ) -> Result<(), crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        let key = Self::xattr_name_parts(name)?;
        let inode_lock = self.get_inode_lock(inode_number);
        let _inode_guard = inode_lock.lock();
        let _allocation_guard = self.allocation_lock.lock();
        let inode = self.read_inode(inode_number).map_err(Self::xattr_error)?;
        if name == scarlet_abi::shield::FILE_ACCESS_ACL {
            self.inode_access(&inode)
                .check_chmod()
                .map_err(|_| Error::PermissionDenied)?;
        }
        let body = self.read_inode_xattr_body(inode_number)?;
        let old_block = self.read_xattr_block(&inode)?;
        if old_block.is_some() && inode.get_blocks() < self.block_size / 512 {
            return Err(Error::Io);
        }
        let key = (key.0, key.1);
        Self::merge_inode_and_external_xattrs(&body.records, old_block.as_ref())?;
        let mut inline_records = body.records.clone();
        let inline_position = inline_records.iter().position(|record| record.key() == key);
        let mut external_records = old_block
            .as_ref()
            .map(|block| block.records.clone())
            .unwrap_or_default();
        let external_position = external_records
            .iter()
            .position(|record| record.key() == key);
        if let Some(inline_position) = inline_position {
            inline_records.remove(inline_position);
        }
        if let Some(external_position) = external_position {
            external_records.remove(external_position);
        }
        if inline_position.is_none() && external_position.is_none() {
            return Err(Error::Missing);
        }
        self.commit_ext2_xattrs(
            inode_number,
            inode,
            body,
            old_block,
            inline_records,
            external_records,
        )
    }

    /// The caller holds the allocation lock and has not published the block in
    /// an inode. Best effort reclamation is appropriate after an I/O failure.
    fn abandon_allocated_xattr_block(&self, block: u32) {
        let _ = self.free_block_unlocked(block);
        self.block_cache.write().remove(u64::from(block));
    }

    /// Release a block after the inode no longer references it. The caller
    /// holds both the per-inode and allocation locks; I/O never runs under an
    /// IRQ spinlock.
    fn release_xattr_block_locked(
        &self,
        block: &Ext2XattrBlock,
    ) -> Result<(), crate::fs::vfs_v2::xattr::Error> {
        use crate::fs::vfs_v2::xattr::Error;
        if block.header.refcount() == 1 {
            self.free_block_unlocked(block.number)
                .map_err(Self::xattr_error)?;
            self.block_cache.write().remove(u64::from(block.number));
        } else {
            let mut data = block.data.clone();
            let refcount = block
                .header
                .refcount()
                .checked_sub(1)
                .ok_or(Error::Unsupported)?;
            data[4..8].copy_from_slice(&refcount.to_le_bytes());
            self.write_block_cached(u64::from(block.number), &data)
                .map_err(Self::xattr_error)?;
        }
        Ok(())
    }

    fn reclaim_xattr_block_for_inode_locked(
        &self,
        inode: &Ext2Inode,
    ) -> Result<(), FileSystemError> {
        let block = self.read_xattr_block(inode).map_err(|error| {
            FileSystemError::new(
                if error == crate::fs::vfs_v2::xattr::Error::Unsupported {
                    FileSystemErrorKind::InvalidData
                } else {
                    FileSystemErrorKind::IoError
                },
                "Failed to validate ext2 xattr block during inode reclamation",
            )
        })?;
        if let Some(block) = block {
            self.release_xattr_block_locked(&block).map_err(|error| {
                FileSystemError::new(
                    if error == crate::fs::vfs_v2::xattr::Error::Unsupported {
                        FileSystemErrorKind::InvalidData
                    } else {
                        FileSystemErrorKind::IoError
                    },
                    "Failed to release ext2 xattr block during inode reclamation",
                )
            })?;
        }
        Ok(())
    }

    /// ext2 keeps the compatible EXT_ATTR feature bit set once an external EA
    /// block has ever been allocated. This runs under the allocation lock.
    fn ensure_xattr_feature(&self) -> Result<(), FileSystemError> {
        let request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Read,
            sector: 2,
            sector_count: 2,
            head: 0,
            cylinder: 0,
            buffer: vec![0u8; 1024],
        });
        let results = self.block_device.submit_requests(vec![request]);
        let mut superblock_data = results
            .first()
            .and_then(|result| result.result.is_ok().then(|| result.request.buffer.clone()))
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::IoError,
                    "Failed to read superblock for ext2 xattr feature update",
                )
            })?;
        if superblock_data.len() < 96 {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Short ext2 superblock while enabling xattrs",
            ));
        }
        let feature_compat = u32::from_le_bytes(superblock_data[92..96].try_into().unwrap());
        if feature_compat & EXT2_FEATURE_COMPAT_EXT_ATTR != 0 {
            return Ok(());
        }
        superblock_data[92..96]
            .copy_from_slice(&(feature_compat | EXT2_FEATURE_COMPAT_EXT_ATTR).to_le_bytes());
        let request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Write,
            sector: 2,
            sector_count: 2,
            head: 0,
            cylinder: 0,
            buffer: superblock_data,
        });
        let results = self.block_device.submit_requests(vec![request]);
        match results.first() {
            Some(result) if result.result.is_ok() => Ok(()),
            _ => Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "Failed to enable ext2 xattr feature bit",
            )),
        }
    }

    /// Read an inode from disk
    pub fn read_inode(&self, inode_num: u32) -> Result<Ext2Inode, FileSystemError> {
        profile_scope!("ext2::read_inode");
        // Check cache first
        {
            let cache = self.inode_cache.read();
            if let Some(inode) = cache.get(inode_num) {
                return Ok(inode);
            }
        }

        // Calculate inode location
        let group = (inode_num - 1) / self.superblock.inodes_per_group;
        let local_inode = (inode_num - 1) % self.superblock.inodes_per_group;

        // Read block group descriptor
        // BGD table starts after the superblock
        // For 1KB blocks: superblock is at block 1, so BGD starts at block 2
        // For 2KB+ blocks: superblock is at block 0, so BGD starts at block 1
        let bgd_table_start_block = if self.block_size == 1024 { 2 } else { 1 };
        let bgd_block = bgd_table_start_block
            + (group * mem::size_of::<Ext2BlockGroupDescriptor>() as u32) / self.block_size;
        let bgd_block_sector = self.block_to_sector(bgd_block as u64);

        let request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Read,
            sector: bgd_block_sector,
            sector_count: (self.block_size / 512) as usize,
            head: 0,
            cylinder: 0,
            buffer: vec![0u8; self.block_size as usize],
        });

        let results = self.block_device.submit_requests(vec![request]);

        let bgd_data = if let Some(result) = results.first() {
            match &result.result {
                Ok(_) => &result.request.buffer,
                Err(_) => {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to read block group descriptor",
                    ));
                }
            }
        } else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No result from block device read",
            ));
        };

        let bgd_offset =
            (group * mem::size_of::<Ext2BlockGroupDescriptor>() as u32) % self.block_size;
        let bgd = Ext2BlockGroupDescriptor::from_bytes(&bgd_data[bgd_offset as usize..])?;

        // Calculate inode table location
        let inode_size = self.superblock.get_inode_size() as u32;
        let inode_block = bgd.inode_table + (local_inode * inode_size) / self.block_size;
        let inode_offset = (local_inode * inode_size) % self.block_size;

        #[cfg(test)]
        crate::println!(
            "[ext2] read_inode: Reading inode {} from block {}, offset {}, inode_size={}",
            inode_num,
            inode_block,
            inode_offset,
            inode_size
        );

        // Read inode
        let inode_sector = self.block_to_sector(inode_block as u64);
        let request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Read,
            sector: inode_sector,
            sector_count: (self.block_size / 512) as usize,
            head: 0,
            cylinder: 0,
            buffer: vec![0u8; self.block_size as usize],
        });

        let results = self.block_device.submit_requests(vec![request]);

        let inode_data = if let Some(result) = results.first() {
            match &result.result {
                Ok(_) => &result.request.buffer,
                Err(_) => {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to read inode",
                    ));
                }
            }
        } else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No result from block device read",
            ));
        };

        let inode = Ext2Inode::from_bytes(&inode_data[inode_offset as usize..])?;

        // Cache the inode with LRU eviction
        {
            let mut cache = self.inode_cache.write();
            cache.insert(inode_num, inode);
        }

        #[cfg(test)]
        unsafe {
            static mut INODE_CALL_COUNT: u64 = 0;
            INODE_CALL_COUNT += 1;
            // Print inode cache stats periodically (every 50th call)
            if INODE_CALL_COUNT % 50 == 0 {
                let cache = self.inode_cache.read();
                cache.print_stats("Inode");
            }
        }

        Ok(inode)
    }

    /// Read directory entries from an inode
    pub fn read_directory_entries(
        &self,
        inode: &Ext2Inode,
    ) -> Result<Vec<Ext2DirectoryEntry>, FileSystemError> {
        profile_scope!("ext2::read_directory_entries");

        let mut entries = Vec::new();
        let num_blocks = (inode.size as u64 + self.block_size as u64 - 1) / self.block_size as u64;

        if num_blocks == 0 {
            return Ok(entries);
        }

        // Use batched block reading for better performance
        let block_nums = self.get_inode_blocks(inode, 0, num_blocks)?;

        // Filter out zero blocks and collect valid block numbers
        let mut valid_blocks = Vec::new();
        for &block_num in &block_nums {
            if block_num > 0 {
                valid_blocks.push(block_num);
            }
        }

        if valid_blocks.is_empty() {
            return Ok(entries);
        }

        // Read all blocks at once using the cached method
        let blocks_data = self.read_blocks_cached(&valid_blocks)?;

        // Process each block
        for block_data in blocks_data {
            let mut offset = 0;
            while offset < self.block_size as usize {
                if offset + 8 > self.block_size as usize {
                    break;
                }

                let entry = Ext2DirectoryEntry::from_bytes(&block_data[offset..])?;
                if entry.entry.get_inode() == 0 {
                    let rec_len = entry.entry.get_rec_len();
                    if rec_len == 0 {
                        break;
                    }
                    offset += rec_len as usize;
                    continue;
                }

                let rec_len = entry.entry.get_rec_len();
                entries.push(entry);
                offset += rec_len as usize;

                if rec_len == 0 {
                    break;
                }
            }
        }

        Ok(entries)
    }

    /// Get the block number for a logical block within an inode
    fn get_inode_block(
        &self,
        inode: &Ext2Inode,
        logical_block: u64,
    ) -> Result<u64, FileSystemError> {
        profile_scope!("ext2::get_inode_block");
        let blocks_per_indirect = self.block_size / 4; // Each pointer is 4 bytes

        if logical_block < 12 {
            // Direct blocks
            Ok(inode.block[logical_block as usize] as u64)
        } else if logical_block < 12 + blocks_per_indirect as u64 {
            // Single indirect
            let indirect_block = inode.block[12] as u64;
            if indirect_block == 0 {
                return Ok(0);
            }

            let index = logical_block - 12;
            let indirect_data = self.read_block_cached(indirect_block)?;

            let block_ptr = u32::from_le_bytes([
                indirect_data[index as usize * 4],
                indirect_data[index as usize * 4 + 1],
                indirect_data[index as usize * 4 + 2],
                indirect_data[index as usize * 4 + 3],
            ]);

            Ok(block_ptr as u64)
        } else if logical_block
            < 12 + blocks_per_indirect as u64
                + blocks_per_indirect as u64 * blocks_per_indirect as u64
        {
            // Double indirect
            let double_indirect_block = inode.block[13] as u64;
            if double_indirect_block == 0 {
                return Ok(0);
            }

            let offset_in_double = logical_block - 12 - blocks_per_indirect as u64;
            let first_indirect_index = offset_in_double / blocks_per_indirect as u64;
            let second_indirect_index = offset_in_double % blocks_per_indirect as u64;

            // Read double indirect block
            let double_indirect_data = self.read_block_cached(double_indirect_block)?;

            // Get the first level indirect block pointer
            let first_indirect_ptr = u32::from_le_bytes([
                double_indirect_data[first_indirect_index as usize * 4],
                double_indirect_data[first_indirect_index as usize * 4 + 1],
                double_indirect_data[first_indirect_index as usize * 4 + 2],
                double_indirect_data[first_indirect_index as usize * 4 + 3],
            ]);

            if first_indirect_ptr == 0 {
                return Ok(0);
            }

            // Read the first level indirect block
            let first_indirect_data = self.read_block_cached(first_indirect_ptr as u64)?;

            // Get the final block pointer
            let block_ptr = u32::from_le_bytes([
                first_indirect_data[second_indirect_index as usize * 4],
                first_indirect_data[second_indirect_index as usize * 4 + 1],
                first_indirect_data[second_indirect_index as usize * 4 + 2],
                first_indirect_data[second_indirect_index as usize * 4 + 3],
            ]);

            Ok(block_ptr as u64)
        } else {
            let pointers = u64::from(blocks_per_indirect);
            let triple_start = 12 + pointers + pointers * pointers;
            let mut relative = logical_block - triple_start;
            if relative >= pointers * pointers * pointers {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::ValueOverflow,
                    "ext2 logical block exceeds pointer tree",
                ));
            }
            let mut block = u64::from(inode.block[14]);
            for divisor in [pointers * pointers, pointers, 1] {
                if block == 0 {
                    return Ok(0);
                }
                let data = self.read_block_cached(block)?;
                let offset = (relative / divisor) as usize * 4;
                block = u64::from(u32::from_le_bytes(
                    data[offset..offset + 4].try_into().unwrap(),
                ));
                relative %= divisor;
            }
            Ok(block)
        }
    }

    /// Get multiple contiguous block numbers for logical blocks within an inode (batched version)
    /// This function efficiently maps multiple logical blocks to physical blocks, reducing
    /// the number of indirect block reads by batching them together.
    fn get_inode_blocks(
        &self,
        inode: &Ext2Inode,
        start_logical_block: u64,
        count: u64,
    ) -> Result<Vec<u64>, FileSystemError> {
        profile_scope!("ext2::get_inode_blocks");
        if count == 0 {
            return Ok(Vec::new());
        }

        let blocks_per_indirect = self.block_size / 4; // Each pointer is 4 bytes
        let mut result = Vec::with_capacity(count as usize);

        let mut current_block = start_logical_block;
        let end_block = start_logical_block + count;

        // For simplicity, we'll read blocks as needed rather than using a complex cache

        while current_block < end_block {
            if current_block < 12 {
                // Direct blocks - process all direct blocks in this range
                let direct_end = (end_block).min(12);
                for i in current_block..direct_end {
                    result.push(inode.block[i as usize] as u64);
                }
                current_block = direct_end;
            } else if current_block < 12 + blocks_per_indirect as u64 {
                // Single indirect blocks
                let indirect_block = inode.block[12] as u64;
                if indirect_block == 0 {
                    // All blocks in this range are zero
                    let indirect_end = (end_block).min(12 + blocks_per_indirect as u64);
                    for _ in current_block..indirect_end {
                        result.push(0);
                    }
                    current_block = indirect_end;
                } else {
                    let indirect_data = self.read_block_cached(indirect_block)?;
                    let indirect_end = (end_block).min(12 + blocks_per_indirect as u64);

                    for logical_block in current_block..indirect_end {
                        let index = logical_block - 12;
                        let block_ptr = u32::from_le_bytes([
                            indirect_data[index as usize * 4],
                            indirect_data[index as usize * 4 + 1],
                            indirect_data[index as usize * 4 + 2],
                            indirect_data[index as usize * 4 + 3],
                        ]);
                        result.push(block_ptr as u64);
                    }
                    current_block = indirect_end;
                }
            } else if current_block
                < 12 + blocks_per_indirect as u64
                    + blocks_per_indirect as u64 * blocks_per_indirect as u64
            {
                // Double indirect
                let double_indirect_block = inode.block[13] as u64;
                if double_indirect_block == 0 {
                    // All blocks in this range are zero
                    let double_indirect_end = (end_block).min(
                        12 + blocks_per_indirect as u64
                            + blocks_per_indirect as u64 * blocks_per_indirect as u64,
                    );
                    for _ in current_block..double_indirect_end {
                        result.push(0);
                    }
                    current_block = double_indirect_end;
                } else {
                    // Optimized double indirect block handling
                    let double_indirect_data = self.read_block_cached(double_indirect_block)?;
                    let double_indirect_end = (end_block).min(
                        12 + blocks_per_indirect as u64
                            + blocks_per_indirect as u64 * blocks_per_indirect as u64,
                    );

                    let first_single_indirect_start = 12 + blocks_per_indirect as u64;
                    let first_single_indirect_index = ((current_block
                        - first_single_indirect_start)
                        / blocks_per_indirect as u64)
                        as usize;
                    let offset_in_first_single_indirect = ((current_block
                        - first_single_indirect_start)
                        % blocks_per_indirect as u64)
                        as usize;

                    let last_single_indirect_index =
                        ((double_indirect_end - 1 - first_single_indirect_start)
                            / blocks_per_indirect as u64) as usize;

                    for single_indirect_index in
                        first_single_indirect_index..=last_single_indirect_index
                    {
                        let single_indirect_ptr = u32::from_le_bytes([
                            double_indirect_data[single_indirect_index * 4],
                            double_indirect_data[single_indirect_index * 4 + 1],
                            double_indirect_data[single_indirect_index * 4 + 2],
                            double_indirect_data[single_indirect_index * 4 + 3],
                        ]) as u64;

                        if single_indirect_ptr == 0 {
                            // This entire single indirect block is sparse
                            let blocks_in_this_indirect = if single_indirect_index
                                == last_single_indirect_index
                            {
                                let offset_in_last_single_indirect =
                                    ((double_indirect_end - 1 - first_single_indirect_start)
                                        % blocks_per_indirect as u64)
                                        as usize
                                        + 1;
                                if single_indirect_index == first_single_indirect_index {
                                    offset_in_last_single_indirect - offset_in_first_single_indirect
                                } else {
                                    offset_in_last_single_indirect
                                }
                            } else if single_indirect_index == first_single_indirect_index {
                                blocks_per_indirect as usize - offset_in_first_single_indirect
                            } else {
                                blocks_per_indirect as usize
                            };

                            for _ in 0..blocks_in_this_indirect {
                                result.push(0);
                            }
                        } else {
                            // Read this single indirect block
                            let single_indirect_data =
                                self.read_block_cached(single_indirect_ptr)?;

                            let start_offset =
                                if single_indirect_index == first_single_indirect_index {
                                    offset_in_first_single_indirect
                                } else {
                                    0
                                };
                            let end_offset = if single_indirect_index == last_single_indirect_index
                            {
                                ((double_indirect_end - 1 - first_single_indirect_start)
                                    % blocks_per_indirect as u64)
                                    as usize
                                    + 1
                            } else {
                                blocks_per_indirect as usize
                            };

                            for offset in start_offset..end_offset {
                                let block_ptr = u32::from_le_bytes([
                                    single_indirect_data[offset * 4],
                                    single_indirect_data[offset * 4 + 1],
                                    single_indirect_data[offset * 4 + 2],
                                    single_indirect_data[offset * 4 + 3],
                                ]);
                                result.push(block_ptr as u64);
                            }
                        }
                    }
                    current_block = double_indirect_end;
                }
            } else {
                result.push(self.get_inode_block(inode, current_block)?);
                current_block += 1;
            }
        }

        Ok(result)
    }

    /// Read the entire content of a file given its inode number (optimized)
    pub fn read_file_content(
        &self,
        inode_num: u32,
        size: usize,
    ) -> Result<Vec<u8>, FileSystemError> {
        profile_scope!("ext2::read_file_content");
        let inode = self.read_inode(inode_num)?;
        let mut content = Vec::with_capacity(size);

        let num_blocks = (size as u64 + self.block_size as u64 - 1) / self.block_size as u64;
        if num_blocks == 0 {
            return Ok(content);
        }

        // Use batched block reading for better performance
        let block_nums = self.get_inode_blocks(&inode, 0, num_blocks)?;

        let mut block_nums_to_read = Vec::new();
        for &block_num in block_nums.iter() {
            if block_num > 0 {
                block_nums_to_read.push(block_num);
            } else {
                // If there are pending blocks to read, read them first
                if !block_nums_to_read.is_empty() {
                    let blocks_data = self.read_blocks_cached(&block_nums_to_read)?;
                    for data in blocks_data {
                        content.extend_from_slice(&data);
                    }
                    block_nums_to_read.clear();
                }
                // Handle sparse block by adding zeros
                let len_to_add = core::cmp::min(self.block_size as usize, size - content.len());
                content.extend(core::iter::repeat(0).take(len_to_add));
            }
        }

        if !block_nums_to_read.is_empty() {
            let blocks_data = self.read_blocks_cached(&block_nums_to_read)?;
            for data in blocks_data {
                content.extend_from_slice(&data);
            }
        }

        // Truncate to the exact size
        content.truncate(size);
        Ok(content)
    }

    /// Read a single page (4096 bytes) of file content into physical memory.
    ///
    /// This is used by the page cache manager for demand paging.
    /// The page is filled with zeros if beyond EOF.
    pub fn read_page_content(
        &self,
        inode_num: u32,
        page_index: u64,
        paddr: u64,
    ) -> Result<(), FileSystemError> {
        self.read_pages_content(inode_num, &[(page_index, paddr)])
    }

    /// Fill private page-cache allocations with batched filesystem-block I/O.
    /// Sparse blocks and the tail past EOF stay zero. Existing cached pages
    /// are excluded by the page cache, so dirty data is never overwritten.
    pub fn read_pages_content(
        &self,
        inode_num: u32,
        pages: &[(u64, u64)],
    ) -> Result<(), FileSystemError> {
        use crate::environment::PAGE_SIZE;
        use crate::vm::addr::phys_to_virt;

        profile_scope!("ext2::read_pages_content");
        let inode = self.read_inode(inode_num)?;
        let file_size = u64::from(inode.get_size());
        let block_size = self.block_size as u64;
        let mut block_nums = Vec::new();
        let mut copies = Vec::new();
        for &(page_index, paddr) in pages {
            let page_offset = page_index.checked_mul(PAGE_SIZE as u64).ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::InvalidData,
                    "Page offset overflow while reading ext2 file",
                )
            })?;
            let page_ptr = phys_to_virt(paddr) as *mut u8;
            // These allocations are private until the whole load succeeds.
            unsafe { core::ptr::write_bytes(page_ptr, 0, PAGE_SIZE) };
            if page_offset >= file_size {
                continue;
            }
            let bytes_in_page = (file_size - page_offset).min(PAGE_SIZE as u64) as usize;
            let first_block = page_offset / block_size;
            let count = (page_offset % block_size + bytes_in_page as u64).div_ceil(block_size);
            let blocks = self.get_inode_blocks(&inode, first_block, count)?;
            let mut copied = 0;
            for (index, block) in blocks.into_iter().enumerate() {
                let block_offset = if index == 0 {
                    (page_offset % block_size) as usize
                } else {
                    0
                };
                let len = (self.block_size as usize - block_offset).min(bytes_in_page - copied);
                if block != 0 {
                    block_nums.push(block);
                    copies.push((page_ptr, copied, block_offset, len));
                }
                copied += len;
            }
        }
        // File data already has a canonical home in the global page cache.
        // Do not duplicate it in the metadata/block cache: a sequential ELF
        // read used to fill that cache, evict metadata and scan all entries
        // under its IRQ-off write lock for each new file block.
        let data = self.read_blocks(&block_nums, false)?;
        for (block, (page_ptr, page_offset, block_offset, len)) in data.iter().zip(copies) {
            unsafe {
                core::ptr::copy_nonoverlapping(
                    block.as_ptr().add(block_offset),
                    page_ptr.add(page_offset),
                    len,
                );
            }
        }
        Ok(())
    }

    /// Pin requested file pages in bounded I/O batches. This is also the ELF
    /// loader's path, so a large executable is no longer read one page per
    /// command. No speculative pages beyond the caller's range are loaded.
    fn pin_file_pages(
        &self,
        inode_num: u32,
        first_page: u64,
        count: usize,
    ) -> Result<Vec<crate::mem::page_cache::PinnedPage>, crate::object::capability::StreamError>
    {
        use crate::mem::page_cache::PageCacheManager;
        use crate::object::capability::StreamError;

        let cache_id =
            crate::fs::vfs_v2::cache::CacheId::new((self.fs_id().get() << 32) | inode_num as u64);
        const READ_BATCH_PAGES: usize = 64;
        let mut pages = Vec::with_capacity(count);
        while pages.len() < count {
            let first = first_page
                .checked_add(pages.len() as u64)
                .ok_or(StreamError::InvalidArgument)?;
            let batch = PageCacheManager::global()
                .pin_or_load_range(
                    cache_id,
                    first,
                    (count - pages.len()).min(READ_BATCH_PAGES),
                    |missing| {
                        self.read_pages_content(inode_num, missing)
                            .map_err(|_| "Failed to load ext2 pages")
                    },
                )
                .map_err(|_| StreamError::IoError)?;
            pages.extend(batch);
        }
        Ok(pages)
    }

    /// Write dirty page-cache pages without constructing a full-file buffer.
    ///
    /// The old close path copied the complete file into one `Vec` before
    /// writing it. A growing video spool therefore needed a second contiguous
    /// allocation as large as the stream. This routine retains at most 64 ext2
    /// blocks (normally 256 KiB) and commits the inode once per flush.
    /// The caller must hold this inode's lock through the page-cache dirty-flag
    /// clearing too, so another write cannot be mistaken for persisted data.
    fn write_cached_pages_locked(
        &self,
        inode_num: u32,
        file_size: usize,
        pages: &[(u64, u64)],
    ) -> Result<(), FileSystemError> {
        self.write_cached_pages_inner(inode_num, file_size, pages, true)
    }

    /// Truncate writeback updates allocated pointers but leaves the old EOF
    /// visible until the discarded disk tail has also been cleared.
    fn write_cached_pages_inner(
        &self,
        inode_num: u32,
        file_size: usize,
        pages: &[(u64, u64)],
        publish_size: bool,
    ) -> Result<(), FileSystemError> {
        profile_scope!("ext2::write_cached_pages");

        if pages.is_empty() {
            return Ok(());
        }
        let file_size_u32 = u32::try_from(file_size).map_err(|_| {
            FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "ext2 file is too large for 32-bit inode size",
            )
        })?;
        let block_size = self.block_size as usize;
        if block_size == 0 || crate::environment::PAGE_SIZE % block_size != 0 {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "ext2 block size is incompatible with page cache",
            ));
        }

        let mut inode = self.read_inode(inode_num)?;
        let pointers = u64::from(self.block_size / 4);
        let allocation_limit = 12 + pointers + pointers * pointers;
        for &(page_index, paddr) in pages {
            let page_offset = page_index
                .checked_mul(crate::environment::PAGE_SIZE as u64)
                .ok_or_else(|| {
                    FileSystemError::new(
                        FileSystemErrorKind::ValueOverflow,
                        "ext2 page writeback offset overflow",
                    )
                })?;
            if page_offset >= file_size as u64 {
                continue;
            }
            let end =
                (file_size as u64 - page_offset).min(crate::environment::PAGE_SIZE as u64) as usize;
            let first = page_offset / block_size as u64;
            if first + (end.div_ceil(block_size) as u64) <= allocation_limit {
                continue;
            }
            for offset in (0..end).step_by(block_size) {
                let logical = first + (offset / block_size) as u64;
                if logical < allocation_limit || self.get_inode_block(&inode, logical)? != 0 {
                    continue;
                }
                let bytes = unsafe {
                    core::slice::from_raw_parts(
                        (crate::vm::addr::phys_to_virt(paddr) as *const u8).add(offset),
                        (end - offset).min(block_size),
                    )
                };
                if bytes.iter().any(|byte| *byte != 0) {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::NotSupported,
                        "Allocating triple indirect blocks is not supported",
                    ));
                }
            }
        }
        let mut write_blocks = BTreeMap::new();
        const WRITEBACK_BLOCK_BATCH: usize = 64;

        let pages_per_batch =
            (WRITEBACK_BLOCK_BATCH * block_size / crate::environment::PAGE_SIZE).max(1);
        for batch in pages.chunks(pages_per_batch) {
            // Keep allocation and indirect-block updates at the writeback
            // batch size, not the page size. With 4 KiB filesystem blocks,
            // per-page allocation would rewrite the same bitmap and group
            // descriptor once for every data block.
            let mut pending = Vec::new();
            for &(page_index, paddr) in batch {
                let page_offset = usize::try_from(page_index)
                    .ok()
                    .and_then(|index| index.checked_mul(crate::environment::PAGE_SIZE))
                    .ok_or_else(|| {
                        FileSystemError::new(
                            FileSystemErrorKind::InvalidData,
                            "ext2 page writeback offset overflow",
                        )
                    })?;
                if page_offset >= file_size {
                    continue;
                }
                let page_end = page_offset
                    .saturating_add(crate::environment::PAGE_SIZE)
                    .min(file_size);
                let first = page_offset / block_size;
                let count = (page_end - page_offset).div_ceil(block_size);
                let mut blocks = self.get_inode_blocks(&inode, first as u64, count as u64)?;
                blocks.resize(count, 0);
                for (relative, block) in blocks.into_iter().enumerate() {
                    let offset = relative * block_size;
                    let len = (page_end - page_offset - offset).min(block_size);
                    // A page can span allocated data and sparse holes. Writing
                    // one byte in it must not allocate its zero-filled holes.
                    if block == 0 {
                        let bytes = unsafe {
                            core::slice::from_raw_parts(
                                (crate::vm::addr::phys_to_virt(paddr) as *const u8).add(offset),
                                len,
                            )
                        };
                        if bytes.iter().all(|byte| *byte == 0) {
                            continue;
                        }
                        let pointers = u64::from(self.block_size / 4);
                        if (first + relative) as u64 >= 12 + pointers + pointers * pointers {
                            return Err(FileSystemError::new(
                                FileSystemErrorKind::NotSupported,
                                "Allocating triple indirect blocks is not supported",
                            ));
                        }
                    }
                    pending.push(((first + relative) as u64, block, paddr, offset, len));
                }
            }

            let missing = pending.iter().filter(|entry| entry.1 == 0).count();
            let mut allocated = self.allocate_blocks_contiguous(missing as u32)?.into_iter();
            let mut assignments = Vec::with_capacity(missing);
            for (logical, block, ..) in &mut pending {
                if *block == 0 {
                    *block = allocated.next().ok_or_else(|| {
                        FileSystemError::new(
                            FileSystemErrorKind::NoSpace,
                            "Incomplete ext2 allocation batch",
                        )
                    })?;
                    assignments.push((
                        *logical,
                        u32::try_from(*block).map_err(|_| {
                            FileSystemError::new(
                                FileSystemErrorKind::InvalidData,
                                "ext2 allocated block number overflow",
                            )
                        })?,
                    ));
                }
            }
            if !assignments.is_empty() {
                let tables = self.set_inode_blocks_simple_batch(&mut inode, &assignments)?;
                self.add_inode_allocated_blocks(&mut inode, missing as u32 + tables)?;
            }

            for (_, block, paddr, offset, len) in pending {
                let mut block_data = vec![0u8; block_size];
                // SAFETY: the page-cache callback retains the source pages
                // throughout writeback, and offset + len fits in one page.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        (crate::vm::addr::phys_to_virt(paddr) as *const u8).add(offset),
                        block_data.as_mut_ptr(),
                        len,
                    );
                }
                write_blocks.insert(block, block_data);
            }
            if !write_blocks.is_empty() {
                self.write_blocks_cached(&write_blocks)?;
                write_blocks.clear();
            }
        }

        if !write_blocks.is_empty() {
            self.write_blocks_cached(&write_blocks)?;
        }

        if publish_size {
            inode.size = file_size_u32.to_le();
        }
        let cache_id =
            crate::fs::vfs_v2::cache::CacheId::new((self.fs_id().get() << 32) | inode_num as u64);
        let modified_time = crate::mem::page_cache::PageCacheManager::global()
            .cached_object_modified_time(cache_id)
            .map(|seconds| seconds as u32)
            .or_else(current_timestamp);
        if let Some(time) = modified_time {
            inode.mtime = time.to_le();
        }
        let changed_time = crate::mem::page_cache::PageCacheManager::global()
            .cached_object_changed_time(cache_id)
            .map(|seconds| seconds as u32)
            .or_else(current_timestamp);
        if let Some(time) = changed_time {
            inode.ctime = time.to_le();
        }
        self.write_inode(inode_num, &inode)?;
        self.inode_cache.write().insert(inode_num, inode);
        Ok(())
    }

    fn inode_access(&self, inode: &Ext2Inode) -> InodeAccess {
        InodeAccess {
            owner: inode.native_owner(),
            mode: u32::from(inode.get_mode() & 0o7777),
        }
    }

    fn set_inode_mode(&self, number: u32, mode: u32) -> Result<(), FileSystemError> {
        let lock = self.get_inode_lock(number);
        let _guard = lock.lock();
        let mut inode = self.read_inode(number)?;
        self.inode_access(&inode).check_chmod()?;
        inode.mode = ((inode.get_mode() & EXT2_S_IFMT) | (mode as u16 & 0o7777)).to_le();
        if let Some(now) = current_timestamp() {
            inode.ctime = now.to_le();
        }
        self.write_inode(number, &inode)?;
        self.inode_cache.write().insert(number, inode);
        Ok(())
    }

    fn set_inode_owner(
        &self,
        inode_num: u32,
        principal: Option<crate::shield::identity::Principal>,
        group: Option<crate::shield::identity::Group>,
    ) -> Result<(), FileSystemError> {
        let task = crate::task::mytask().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::PermissionDenied,
                "Owner authority required",
            )
        })?;
        let inode_lock = self.get_inode_lock(inode_num);
        let _guard = inode_lock.lock();
        let mut inode = self.read_inode(inode_num)?;
        let mut owner = inode.native_owner();
        if !task
            .credentials
            .read()
            .permits_owner_change(owner, principal, group)
        {
            return Err(FileSystemError::new(
                FileSystemErrorKind::PermissionDenied,
                "Owner change denied",
            ));
        }
        if let Some(principal) = principal {
            owner.principal = principal;
        }
        if let Some(group) = group {
            owner.group = group;
        }
        inode.set_native_owner(owner);
        if let Some(now) = current_timestamp() {
            inode.ctime = now.to_le();
        }
        self.write_inode(inode_num, &inode)?;
        self.inode_cache.write().insert(inode_num, inode);
        Ok(())
    }
    fn set_inode_times(
        &self,
        inode_num: u32,
        times: crate::fs::FileTimeUpdate,
    ) -> Result<(), FileSystemError> {
        let checked = |value: u64| {
            u32::try_from(value).map_err(|_| {
                FileSystemError::new(
                    FileSystemErrorKind::ValueOverflow,
                    "Timestamp exceeds ext2 range",
                )
            })
        };
        let accessed = times.accessed.map(checked).transpose()?;
        let modified = times.modified.map(checked).transpose()?;
        if accessed.is_none() && modified.is_none() {
            return Ok(());
        }
        let inode_lock = self.get_inode_lock(inode_num);
        let _inode_guard = inode_lock.lock();
        let mut inode = self.read_inode(inode_num)?;
        if let Some(time) = accessed {
            inode.atime = time.to_le();
        }
        if let Some(time) = modified {
            inode.mtime = time.to_le();
        }
        if let Some(now) = current_timestamp() {
            inode.ctime = now.to_le();
        }
        self.write_inode(inode_num, &inode)?;
        self.inode_cache.write().insert(inode_num, inode);
        // Directory and symlink contents bypass the regular-file page cache.
        // Recording their size/mtime here would hide later directory mutations.
        if inode.get_mode() & EXT2_S_IFMT == EXT2_S_IFREG {
            let cache_id = crate::fs::vfs_v2::cache::CacheId::new(
                (self.fs_id().get() << 32) | inode_num as u64,
            );
            crate::mem::page_cache::PageCacheManager::global().set_object_times(
                cache_id,
                inode.get_size() as usize,
                modified.map(u64::from),
                u64::from(inode.get_ctime()),
            );
        }
        Ok(())
    }

    /// Write an inode to disk
    fn write_inode(&self, inode_number: u32, inode: &Ext2Inode) -> Result<(), FileSystemError> {
        let inode_bytes = unsafe {
            core::slice::from_raw_parts(
                inode as *const Ext2Inode as *const u8,
                core::mem::size_of::<Ext2Inode>(),
            )
        };
        self.write_inode_record_bytes(inode_number, inode_bytes)
    }

    /// Initialize the complete record when allocating a new inode identity.
    /// Ordinary updates preserve its tail; creation must discard the previous
    /// identity's extra fields and inode-body attributes, including labels.
    fn write_new_inode(&self, inode_number: u32, inode: &Ext2Inode) -> Result<(), FileSystemError> {
        let mut record = vec![0; self.superblock.get_inode_size() as usize];
        let prefix = record
            .get_mut(..mem::size_of::<Ext2Inode>())
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::InvalidData, "Short ext2 inode record")
            })?;
        let bytes = unsafe {
            core::slice::from_raw_parts(
                inode as *const Ext2Inode as *const u8,
                mem::size_of::<Ext2Inode>(),
            )
        };
        prefix.copy_from_slice(bytes);
        self.write_inode_record_bytes(inode_number, &record)
    }

    /// Publish the original fields and an optional inode-body EA area in one
    /// read-modify-write of the shared inode-table block.
    fn write_inode_record_bytes(
        &self,
        inode_number: u32,
        inode_bytes: &[u8],
    ) -> Result<(), FileSystemError> {
        profile_scope!("ext2::write_inode");
        let configured_inode_size = self.superblock.get_inode_size() as usize;
        if inode_bytes.len() < mem::size_of::<Ext2Inode>()
            || inode_bytes.len() > configured_inode_size
        {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Invalid ext2 inode record length",
            ));
        }
        let inode = Ext2Inode::from_bytes(inode_bytes)?;
        // Calculate which block group contains this inode
        let inodes_per_group = self.superblock.inodes_per_group;
        let group_number = (inode_number - 1) / inodes_per_group;
        let inode_index = (inode_number - 1) % inodes_per_group;

        let bgd = self.read_group_descriptor(group_number)?;
        let inode_table_block = bgd.get_inode_table();

        // Calculate the block and offset within that block for this inode
        let inode_size = self.superblock.get_inode_size() as u32;
        let inodes_per_block = self.block_size / inode_size;
        let block_offset = inode_index / inodes_per_block;
        let inode_offset_in_block = (inode_index % inodes_per_block) * inode_size;

        let target_block = inode_table_block + block_offset;
        let target_sector = self.block_to_sector(target_block as u64);

        // Different inodes commonly share one inode-table block. Their per-inode
        // locks do not prevent one inode's whole-block RMW from replacing a
        // neighbor's concurrently committed bytes or 256-byte inode tail.
        let table_block_lock = self.get_inode_table_block_lock(target_block as u64);
        let _table_block_guard = table_block_lock.lock();

        // Read the current block containing the inode
        let read_request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Read,
            sector: target_sector as usize,
            sector_count: (self.block_size / 512) as usize,
            head: 0,
            cylinder: 0,
            buffer: vec![0u8; self.block_size as usize],
        });

        let read_results = self.block_device.submit_requests(vec![read_request]);

        let mut block_data = if let Some(result) = read_results.first() {
            match &result.result {
                Ok(_) => result.request.buffer.clone(),
                Err(_) => {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to read inode table block",
                    ));
                }
            }
        } else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No result from inode table block read",
            ));
        };

        #[cfg(test)]
        self.observe_inode_table_write(target_block as u64);

        // Write the inode data into the block
        let start_offset = inode_offset_in_block as usize;
        let end_offset = start_offset + inode_bytes.len();

        if end_offset > block_data.len() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Inode data would exceed block boundary",
            ));
        }

        block_data[start_offset..end_offset].copy_from_slice(inode_bytes);

        // Write the modified block back to disk
        let write_request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Write,
            sector: target_sector as usize,
            sector_count: (self.block_size / 512) as usize,
            head: 0,
            cylinder: 0,
            buffer: block_data,
        });

        let write_results = self.block_device.submit_requests(vec![write_request]);

        if let Some(result) = write_results.first() {
            match &result.result {
                Ok(_) => {
                    // Invalidate block cache and update inode cache
                    // Do this AFTER successful write to ensure consistency
                    let mut cache = self.block_cache.write();
                    cache.remove(target_block.into());
                    let mut inode_cache = self.inode_cache.write();
                    inode_cache.insert(inode_number, inode.clone());
                    Ok(())
                }
                Err(e) => {
                    crate::println!(
                        "[ext2] write_inode: Failed to write inode {} to block {}: {:?}",
                        inode_number,
                        target_block,
                        e
                    );
                    Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to write inode to disk",
                    ))
                }
            }
        } else {
            Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No result from inode write",
            ))
        }
    }

    /// Allocate a new data block using proper bitmap management
    fn allocate_block(&self) -> Result<u64, FileSystemError> {
        profile_scope!("ext2::allocate_block");

        self.with_allocation_lock(|| self.allocate_block_locked())
    }

    /// Allocate a block while the caller already serializes allocator state
    /// through `allocation_lock`. The sleepable mutex is not re-entrant.
    fn allocate_block_locked(&self) -> Result<u64, FileSystemError> {
        // Try to allocate from any available group
        let total_groups = (self.superblock.blocks_count + self.superblock.blocks_per_group - 1)
            / self.superblock.blocks_per_group;

        #[cfg(test)]
        {
            let blocks_count = self.superblock.blocks_count;
            let blocks_per_group = self.superblock.blocks_per_group;

            crate::println!(
                "[ext2] allocate_block: total_groups={}, blocks_count={}, blocks_per_group={}",
                total_groups,
                blocks_count,
                blocks_per_group
            );
        }

        for group in 0..total_groups {
            #[cfg(test)]
            crate::println!("[ext2] allocate_block: trying group {}", group);

            match self.allocate_block_in_group(group) {
                Ok(block_num) => {
                    return Ok(block_num);
                }
                Err(FileSystemError {
                    kind: FileSystemErrorKind::NoSpace,
                    ..
                }) => {
                    // Try next group
                    #[cfg(test)]
                    crate::println!("[ext2] allocate_block: group {} full, trying next", group);
                    continue;
                }
                Err(e) => {
                    #[cfg(test)]
                    crate::println!("[ext2] allocate_block: group {} error: {:?}", group, e);
                    return Err(e);
                }
            }
        }

        Err(FileSystemError::new(
            FileSystemErrorKind::NoSpace,
            "No free blocks available in any group",
        ))
    }

    /// Allocate a block in a specific group - OPTIMIZED VERSION  
    fn allocate_block_in_group(&self, group: u32) -> Result<u64, FileSystemError> {
        profile_scope!("ext2::allocate_block_in_group");

        #[cfg(test)]
        crate::println!(
            "[ext2] allocate_block_in_group: Starting OPTIMIZED allocation for group {}",
            group
        );

        // Read block group descriptor (descriptor table can span multiple blocks)
        let bgd_table_start_block = if self.block_size == 1024 { 2u64 } else { 1u64 };
        let bgd_entry_size = core::mem::size_of::<Ext2BlockGroupDescriptor>() as u64;
        let bgd_entry_offset_bytes = group as u64 * bgd_entry_size;
        let bgd_block = bgd_table_start_block + (bgd_entry_offset_bytes / self.block_size as u64);
        let bgd_sector = self.block_to_sector(bgd_block);

        let request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Read,
            sector: bgd_sector as usize,
            sector_count: (self.block_size / 512) as usize,
            head: 0,
            cylinder: 0,
            buffer: vec![0u8; self.block_size as usize],
        });

        let results = self.block_device.submit_requests(vec![request]);

        let bgd_data = if let Some(result) = results.first() {
            match &result.result {
                Ok(_) => result.request.buffer.clone(),
                Err(_) => {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to read block group descriptor",
                    ));
                }
            }
        } else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No result from block device read",
            ));
        };

        let bgd_offset = (bgd_entry_offset_bytes % self.block_size as u64) as usize;
        let bgd = Ext2BlockGroupDescriptor::from_bytes(&bgd_data[bgd_offset..])?;

        // Check if there are free blocks
        if bgd.free_blocks_count == 0 {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NoSpace,
                &format!("No free blocks in group {}", group),
            ));
        }

        // Read block bitmap
        let bitmap_block = u32::from_le(bgd.block_bitmap);
        let bitmap_sector = self.block_to_sector(bitmap_block as u64);
        // crate::println!(
        //     "[ext2] allocate_block_in_group: Reading bitmap from block {} (sector {})",
        //     bitmap_block,
        //     bitmap_sector
        // );
        let request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Read,
            sector: bitmap_sector as usize,
            sector_count: (self.block_size / 512) as usize,
            head: 0,
            cylinder: 0,
            buffer: vec![0u8; self.block_size as usize],
        });

        let results = self.block_device.submit_requests(vec![request]);

        let mut bitmap_data = if let Some(result) = results.first() {
            match &result.result {
                Ok(_) => {
                    let data = result.request.buffer.clone();
                    // crate::println!(
                    //     "[ext2] allocate_block_in_group: Read bitmap[738]={:02x} from sector {}",
                    //     data[738],
                    //     bitmap_sector
                    // );
                    data
                }
                Err(_) => {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to read block bitmap",
                    ));
                }
            }
        } else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No result from block device read",
            ));
        };

        // Find first free block in bitmap
        let blocks_per_group = self.superblock.get_blocks_per_group();
        let first_data_block = self.superblock.get_first_data_block();
        let group_start_block = first_data_block + group * blocks_per_group;

        // Start scanning from the first block after the inode table to avoid allocating metadata.
        let inode_size = self.superblock.get_inode_size() as u32;
        let inodes_per_group = self.superblock.get_inodes_per_group();
        let inode_table_blocks =
            (inodes_per_group * inode_size + self.block_size - 1) / self.block_size;
        let inode_table_start_block = bgd.get_inode_table();
        let data_start_block = inode_table_start_block.saturating_add(inode_table_blocks);

        let group_end_block = group_start_block.saturating_add(blocks_per_group);
        let search_end = core::cmp::min(group_end_block, self.superblock.get_blocks_count());

        for block_num in data_start_block..search_end {
            let bit = block_num - group_start_block;
            let byte_index = (bit / 8) as usize;
            let bit_index = bit % 8;

            if byte_index >= bitmap_data.len() {
                break;
            }

            // Check if bit is free (0)
            if (bitmap_data[byte_index] & (1 << bit_index)) == 0 {
                // crate::println!(
                //     "[ext2] allocate_block_in_group: Found free block {} (byte={}, bit={}, bitmap[byte]={:02x})",
                //     block_num,
                //     byte_index,
                //     bit_index,
                //     bitmap_data[byte_index]
                // );
                // OPTIMIZATION: Batch bitmap + BGD updates
                bitmap_data[byte_index] |= 1 << bit_index;
                // crate::println!(
                //     "[ext2] allocate_block_in_group: After set, bitmap[byte]={:02x}",
                //     bitmap_data[byte_index]
                // );

                #[cfg(test)]
                crate::println!(
                    "[ext2] allocate_block_in_group: Found free block {}, batching metadata updates",
                    block_num
                );

                // Enqueue bitmap write
                // crate::println!(
                //     "[ext2] allocate_block_in_group: Writing bitmap[738]={:02x} to sector {}",
                //     bitmap_data[738],
                //     bitmap_sector
                // );
                let bitmap_write = Box::new(crate::device::block::request::BlockIORequest {
                    request_type: crate::device::block::request::BlockIORequestType::Write,
                    sector: bitmap_sector as usize,
                    sector_count: (self.block_size / 512) as usize,
                    head: 0,
                    cylinder: 0,
                    buffer: bitmap_data,
                });
                // Prepare BGD update
                let mut updated_bgd_data = bgd_data.clone();
                let mut bgd_update =
                    Ext2BlockGroupDescriptor::from_bytes(&updated_bgd_data[bgd_offset..])?;
                let current_free_blocks = u16::from_le(bgd_update.free_blocks_count);
                bgd_update.free_blocks_count = (current_free_blocks.saturating_sub(1)).to_le();
                bgd_update.write_to_bytes(&mut updated_bgd_data[bgd_offset..]);

                // Enqueue BGD write
                let bgd_write = Box::new(crate::device::block::request::BlockIORequest {
                    request_type: crate::device::block::request::BlockIORequestType::Write,
                    sector: bgd_sector as usize,
                    sector_count: (self.block_size / 512) as usize,
                    head: 0,
                    cylinder: 0,
                    buffer: updated_bgd_data,
                });
                // Process both writes in one batch
                // crate::println!(
                //     "[ext2] allocate_block_in_group: Writing bitmap+BGD for block {}",
                //     block_num
                // );
                let write_results = self
                    .block_device
                    .submit_requests(vec![bitmap_write, bgd_write]);
                // crate::println!(
                //     "[ext2] allocate_block_in_group: Processed {} requests",
                //     write_results.len()
                // );
                // for (i, r) in write_results.iter().enumerate() {
                //     crate::println!(
                //         "[ext2] allocate_block_in_group: Request {} result: {:?}",
                //         i,
                //         r.result
                //     );
                // }

                // Check each result individually to detect partial failures
                if write_results.len() != 2 {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Expected 2 write requests (bitmap and BGD)",
                    ));
                }
                if write_results[0].result.is_err() {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to write bitmap",
                    ));
                }
                if write_results[1].result.is_err() {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to write BGD",
                    ));
                }

                // crate::println!(
                //     "[ext2] allocate_block_in_group: Write complete for block {}",
                //     block_num
                // );

                {
                    let mut cache = self.block_cache.write();
                    cache.remove(bitmap_block as u64);
                    cache.remove(bgd_block);
                }

                // Update superblock (separate for now - could be batched too)
                self.update_superblock_counts(-1, 0, 0)?;

                #[cfg(test)]
                crate::println!(
                    "[ext2] allocate_block_in_group: Successfully allocated block {} (OPTIMIZED: reduced I/O ops)",
                    block_num
                );
                return Ok(block_num as u64);
            }
        }

        Err(FileSystemError::new(
            FileSystemErrorKind::NoSpace,
            "No free blocks found",
        ))
    }

    /// Allocate multiple contiguous blocks in a specific group - OPTIMIZED VERSION
    fn allocate_blocks_contiguous_in_group(
        &self,
        group: u32,
        count: u32,
    ) -> Result<Vec<u64>, FileSystemError> {
        profile_scope!("ext2::allocate_blocks_contiguous_in_group");

        #[cfg(test)]
        crate::println!(
            "[ext2] allocate_blocks_contiguous_in_group: Starting allocation for {} blocks in group {}",
            count,
            group
        );

        // Read block group descriptor (descriptor table can span multiple blocks)
        let bgd_table_start_block = if self.block_size == 1024 { 2u64 } else { 1u64 };
        let bgd_entry_size = core::mem::size_of::<Ext2BlockGroupDescriptor>() as u64;
        let bgd_entry_offset_bytes = group as u64 * bgd_entry_size;
        let bgd_block = bgd_table_start_block + (bgd_entry_offset_bytes / self.block_size as u64);
        let bgd_sector = self.block_to_sector(bgd_block);

        let request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Read,
            sector: bgd_sector as usize,
            sector_count: (self.block_size / 512) as usize,
            head: 0,
            cylinder: 0,
            buffer: vec![0u8; self.block_size as usize],
        });

        let results = self.block_device.submit_requests(vec![request]);

        let bgd_data = if let Some(result) = results.first() {
            match &result.result {
                Ok(_) => result.request.buffer.clone(),
                Err(_) => {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to read block group descriptor",
                    ));
                }
            }
        } else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No result from block device read",
            ));
        };

        let bgd_offset = (bgd_entry_offset_bytes % self.block_size as u64) as usize;
        let bgd = Ext2BlockGroupDescriptor::from_bytes(&bgd_data[bgd_offset..])?;

        // Check if there are enough free blocks
        let free_blocks_count = u16::from_le(bgd.free_blocks_count);
        if free_blocks_count < count as u16 {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NoSpace,
                &format!(
                    "Insufficient free blocks in group {} (need {}, have {})",
                    group, count, free_blocks_count
                ),
            ));
        }

        // Read block bitmap
        let bitmap_sector = self.block_to_sector(bgd.block_bitmap as u64);
        let request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Read,
            sector: bitmap_sector as usize,
            sector_count: (self.block_size / 512) as usize,
            head: 0,
            cylinder: 0,
            buffer: vec![0u8; self.block_size as usize],
        });

        let results = self.block_device.submit_requests(vec![request]);

        let mut bitmap_data = if let Some(result) = results.first() {
            match &result.result {
                Ok(_) => result.request.buffer.clone(),
                Err(_) => {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to read block bitmap",
                    ));
                }
            }
        } else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No result from block device read",
            ));
        };

        // Find contiguous free blocks in bitmap
        let blocks_per_group = self.superblock.get_blocks_per_group();
        let first_data_block = self.superblock.get_first_data_block();
        let group_start_block = first_data_block + group * blocks_per_group;

        let inode_size = self.superblock.get_inode_size() as u32;
        let inodes_per_group = self.superblock.get_inodes_per_group();
        let inode_table_blocks =
            (inodes_per_group * inode_size + self.block_size - 1) / self.block_size;
        let inode_table_start_block = bgd.get_inode_table();
        let data_start_block = inode_table_start_block.saturating_add(inode_table_blocks);

        let group_end_block = group_start_block.saturating_add(blocks_per_group);
        let search_end = core::cmp::min(group_end_block, self.superblock.get_blocks_count());

        // Search for contiguous free blocks
        for start_block in data_start_block..(search_end.saturating_sub(count - 1)) {
            let mut all_free = true;

            // Check if the next 'count' blocks are all free
            for offset in 0..count {
                let block_num = start_block + offset;
                let bit = block_num - group_start_block;
                let byte_index = (bit / 8) as usize;
                let bit_index = bit % 8;

                if byte_index >= bitmap_data.len() {
                    all_free = false;
                    break;
                }

                // Check if bit is used (1)
                if (bitmap_data[byte_index] & (1 << bit_index)) != 0 {
                    all_free = false;
                    break;
                }
            }

            if all_free {
                // Mark all blocks as used and collect them
                let mut allocated_blocks = Vec::new();
                for offset in 0..count {
                    let block_num = start_block + offset;
                    let bit = block_num - group_start_block;
                    let byte_index = (bit / 8) as usize;
                    let bit_index = bit % 8;

                    bitmap_data[byte_index] |= 1 << bit_index;
                    allocated_blocks.push(block_num as u64);
                }

                #[cfg(test)]
                crate::println!(
                    "[ext2] allocate_blocks_contiguous_in_group: Found {} contiguous blocks starting at {}, batching updates",
                    count,
                    start_block
                );

                // OPTIMIZATION: Batch bitmap + BGD updates

                // Enqueue bitmap write
                let bitmap_write = Box::new(crate::device::block::request::BlockIORequest {
                    request_type: crate::device::block::request::BlockIORequestType::Write,
                    sector: bitmap_sector as usize,
                    sector_count: (self.block_size / 512) as usize,
                    head: 0,
                    cylinder: 0,
                    buffer: bitmap_data,
                });
                // Prepare BGD update (reduce free_blocks_count by count)
                let mut updated_bgd_data = bgd_data.clone();
                let mut bgd_update =
                    Ext2BlockGroupDescriptor::from_bytes(&updated_bgd_data[bgd_offset..])?;
                let current_free_blocks = u16::from_le(bgd_update.free_blocks_count);
                bgd_update.free_blocks_count =
                    (current_free_blocks.saturating_sub(count as u16)).to_le();
                bgd_update.write_to_bytes(&mut updated_bgd_data[bgd_offset..]);

                // Enqueue BGD write
                let bgd_write = Box::new(crate::device::block::request::BlockIORequest {
                    request_type: crate::device::block::request::BlockIORequestType::Write,
                    sector: bgd_sector as usize,
                    sector_count: (self.block_size / 512) as usize,
                    head: 0,
                    cylinder: 0,
                    buffer: updated_bgd_data,
                });
                // Process both writes in one batch
                #[cfg(test)]
                crate::println!(
                    "[ext2] allocate_blocks_contiguous_in_group: Processing 2 writes in batch for {} blocks",
                    count
                );
                let write_results = self
                    .block_device
                    .submit_requests(vec![bitmap_write, bgd_write]);

                if write_results.len() != 2 || write_results.iter().any(|r| r.result.is_err()) {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to write bitmap or BGD",
                    ));
                }

                {
                    let mut cache = self.block_cache.write();
                    cache.remove(bgd.get_block_bitmap() as u64);
                    cache.remove(bgd_block);
                }

                // Update superblock (batch this in the future)
                self.update_superblock_counts(-(count as i32), 0, 0)?;

                #[cfg(test)]
                crate::println!(
                    "[ext2] allocate_blocks_contiguous_in_group: Successfully allocated {} blocks starting at {} (MAJOR OPTIMIZATION: reduced from {} to ~3 I/O ops)",
                    count,
                    start_block,
                    count * 5
                );
                return Ok(allocated_blocks);
            }
        }

        Err(FileSystemError::new(
            FileSystemErrorKind::NoSpace,
            &format!(
                "No {} contiguous free blocks found in group {}",
                count, group
            ),
        ))
    }

    fn allocate_blocks_contiguous(&self, count: u32) -> Result<Vec<u64>, FileSystemError> {
        profile_scope!("ext2::allocate_blocks_contiguous");

        if count == 0 {
            return Ok(Vec::new());
        }

        self.with_allocation_lock(|| {
            if count == 1 {
                let total_groups = (self.superblock.blocks_count + self.superblock.blocks_per_group - 1)
                    / self.superblock.blocks_per_group;

                for group in 0..total_groups {
                    if let Ok(block) = self.allocate_block_in_group(group) {
                        return Ok(vec![block]);
                    }
                }
                return Err(FileSystemError::new(
                    FileSystemErrorKind::NoSpace,
                    "No free blocks available",
                ));
            }

            // Calculate number of groups
            let group_count = (self.superblock.blocks_count + self.superblock.blocks_per_group - 1)
                / self.superblock.blocks_per_group;

            // Strategy 1: Try to allocate full contiguous blocks in each group
            for group in 0..group_count {
                match self.allocate_blocks_contiguous_in_group(group, count) {
                    Ok(blocks) => {
                        #[cfg(test)]
                        crate::println!(
                            "ext2: Allocated {} contiguous blocks starting at {} in group {}",
                            count,
                            blocks[0],
                            group
                        );
                        return Ok(blocks);
                    }
                    Err(FileSystemError {
                        kind: crate::fs::FileSystemErrorKind::NoSpace,
                        ..
                    }) => {
                        // Continue to next group
                        continue;
                    }
                    Err(e) => {
                        // Other errors should be propagated
                        return Err(e);
                    }
                }
            }

            // Strategy 2: Try partial contiguous allocation (split into chunks)
            if count >= 6 {
                // Restored to original threshold for stability
                crate::println!(
                    "ext2: Full contiguous allocation failed, trying partial contiguous allocation"
                );
                let mut allocated_blocks = Vec::new();
                let mut remaining = count;

                // Try to allocate in decreasing chunk sizes
                let chunk_sizes = [count / 2, count / 3, count / 4, 8, 4]; // Reasonable chunk sizes

                for &chunk_size in &chunk_sizes {
                    if chunk_size == 0 || chunk_size >= remaining {
                        continue;
                    }

                    while remaining >= chunk_size {
                        let mut allocated_chunk = false;

                        // Try each group for this chunk size
                        for group in 0..group_count {
                            match self.allocate_blocks_contiguous_in_group(group, chunk_size) {
                                Ok(mut chunk_blocks) => {
                                    #[cfg(test)]
                                    crate::println!(
                                        "ext2: Allocated {} contiguous blocks (chunk) starting at {} in group {}",
                                        chunk_size,
                                        chunk_blocks[0],
                                        group
                                    );
                                    allocated_blocks.append(&mut chunk_blocks);
                                    remaining -= chunk_size;
                                    allocated_chunk = true;
                                    break;
                                }
                                Err(FileSystemError {
                                    kind: crate::fs::FileSystemErrorKind::NoSpace,
                                    ..
                                }) => {
                                    continue; // Try next group
                                }
                                Err(e) => {
                                    // Cleanup and return error
                                    for &block in &allocated_blocks {
                                        if let Err(free_err) = self.free_block_unlocked(block as u32) {
                                            crate::println!(
                                                "ext2: Failed to free block {} during cleanup: {:?}",
                                                block,
                                                free_err
                                            );
                                        }
                                    }
                                return Err(e);
                            }
                        }
                    }

                    if !allocated_chunk {
                        break; // No group can satisfy this chunk size, try smaller
                    }
                }

                if remaining == 0 {
                    // crate::println!(
                    //     "ext2: Successfully allocated {} blocks using partial contiguous strategy",
                    //     count
                    // );
                    return Ok(allocated_blocks);
                }
            }

            // If we have some blocks allocated but not all, continue with individual allocation for remainder
            if !allocated_blocks.is_empty() && remaining > 0 {
                // crate::println!(
                //     "ext2: Partial contiguous allocation successful ({} blocks), using individual allocation for remaining {} blocks",
                //     allocated_blocks.len(),
                //     remaining
                // );

                for _ in 0..remaining {
                    match self.allocate_block_in_group(0) {
                        Ok(block) => allocated_blocks.push(block),
                        Err(e) => {
                            // Cleanup all allocated blocks
                            for &allocated_block in &allocated_blocks {
                                if let Err(free_err) = self.free_block_unlocked(allocated_block as u32) {
                                    crate::println!(
                                        "ext2: Failed to free block {} during cleanup: {:?}",
                                        allocated_block,
                                        free_err
                                    );
                                }
                            }
                            return Err(e);
                        }
                    }
                }

                // crate::println!(
                //     "ext2: Hybrid allocation completed: {} blocks total",
                //     allocated_blocks.len()
                // );
                return Ok(allocated_blocks);
            }

            // Cleanup partial allocations if we couldn't complete
            for &block in &allocated_blocks {
                if let Err(free_err) = self.free_block_unlocked(block as u32) {
                    crate::println!(
                        "ext2: Failed to free block {} during cleanup: {:?}",
                        block,
                        free_err
                    );
                }
            }
        }

        // Strategy 3: Fall back to individual block allocation as last resort
        // crate::println!(
        //     "ext2: All contiguous strategies failed for {} blocks, falling back to individual allocation",
        //     count
        // );
        let mut blocks = Vec::new();
        for _ in 0..count {
            match self.allocate_block_in_group(0) {
                Ok(block) => blocks.push(block),
                Err(e) => {
                    // If individual allocation fails, we need to free the blocks we already allocated
                    for &allocated_block in &blocks {
                        if let Err(free_err) = self.free_block_unlocked(allocated_block as u32) {
                            crate::println!(
                                "ext2: Failed to free block {} during cleanup: {:?}",
                                allocated_block,
                                free_err
                            );
                        }
                    }
                    return Err(e);
                }
            }
        }

        #[cfg(test)]
        crate::println!("ext2: Allocated {} blocks individually as fallback", count);
        Ok(blocks)
        })
    }

    /// Allocate an inode from any group, respecting reserved and final-group bounds.
    fn allocate_inode(&self) -> Result<u32, FileSystemError> {
        profile_scope!("ext2::allocate_inode");
        self.reclaim_unlinked_inodes()?;
        self.with_allocation_lock(|| {
            let per_group = self.superblock.get_inodes_per_group();
            let total = self.superblock.get_inodes_count();
            let first = if u32::from_le(self.superblock.rev_level) == 0 {
                11
            } else {
                u32::from_le(self.superblock.first_ino).max(11)
            };
            for group in 0..total.div_ceil(per_group) {
                let mut bgd = self.read_group_descriptor(group)?;
                if u16::from_le(bgd.free_inodes_count) == 0 {
                    continue;
                }
                let bitmap_block = u64::from(bgd.get_inode_bitmap());
                let mut bitmap = self.read_block_cached(bitmap_block)?;
                let base = group * per_group;
                let count = per_group.min(total - base).min((bitmap.len() * 8) as u32);
                for bit in 0..count {
                    let inode = base + bit + 1;
                    if inode < first || bitmap[bit as usize / 8] & (1 << (bit % 8)) != 0 {
                        continue;
                    }
                    bitmap[bit as usize / 8] |= 1 << (bit % 8);
                    self.write_block_cached(bitmap_block, &bitmap)?;
                    bgd.free_inodes_count = (u16::from_le(bgd.free_inodes_count) - 1).to_le();
                    self.update_group_descriptor(group, &bgd)?;
                    self.update_superblock_counts(0, -1, 0)?;
                    return Ok(inode);
                }
            }
            Err(FileSystemError::new(
                FileSystemErrorKind::NoSpace,
                "No free inodes available in any group",
            ))
        })
    }

    /// Check if a file/directory already exists in the parent directory
    fn check_entry_exists(
        &self,
        parent_inode: u32,
        name: &String,
    ) -> Result<bool, FileSystemError> {
        // Read the parent directory inode
        let parent_dir_inode = self.read_inode(parent_inode)?;

        if !parent_dir_inode.is_dir() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Parent is not a directory",
            ));
        }

        // Use the existing read_directory_entries method for robust parsing
        let entries = self.read_directory_entries(&parent_dir_inode)?;

        // Check each entry for a name match
        for entry in entries {
            let entry_name = &entry.name;

            if entry_name == name {
                return Ok(true); // Entry already exists
            }
        }

        Ok(false) // Entry does not exist
    }

    /// Add a directory entry to a parent directory
    fn add_directory_entry(
        &self,
        parent_inode: u32,
        name: &String,
        child_inode: u32,
        file_type: FileType,
    ) -> Result<(), FileSystemError> {
        profile_scope!("ext2::add_directory_entry");

        // Read the parent directory inode
        let parent_dir_inode = self.read_inode(parent_inode)?;

        if !parent_dir_inode.is_dir() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Parent is not a directory",
            ));
        }

        // Calculate the length of the new directory entry
        // Directory entry format: inode(4) + rec_len(2) + name_len(1) + file_type(1) + name + padding to 4-byte boundary
        let entry_name_len = name.len() as u8;
        let entry_total_len = ((8 + entry_name_len as usize + 3) / 4) * 4; // Round up to 4-byte boundary

        // Convert FileType to ext2 file type
        let ext2_file_type = match file_type {
            FileType::RegularFile => 1,
            FileType::Directory => 2,
            FileType::CharDevice(_) => 3,
            FileType::BlockDevice(_) => 4,
            FileType::Pipe => 5,
            FileType::Socket(_) => 6,
            FileType::SymbolicLink(_) => 7,
            FileType::Unknown => 0,
        };

        // Find a suitable block in the directory with enough space
        let blocks_in_dir = (parent_dir_inode.get_size() as u64 + self.block_size as u64 - 1)
            / self.block_size as u64;

        for block_idx in 0..blocks_in_dir.max(1) {
            let block_num = self.get_inode_block(&parent_dir_inode, block_idx)?;
            if block_num == 0 {
                continue; // Sparse block
            }

            // Read the directory block using cached method
            let mut block_data = self.read_block_cached(block_num)?;

            // Parse directory entries to find available space
            let mut offset = 0;
            let mut last_entry_offset = 0;
            let mut last_entry_rec_len = 0;
            let mut found_entries = false;

            while offset < self.block_size as usize {
                if offset + 8 > block_data.len() {
                    break;
                }

                let entry = Ext2DirectoryEntryRaw::from_bytes(&block_data[offset..])?;
                let rec_len = entry.get_rec_len();

                if rec_len == 0 {
                    break; // Invalid entry
                }

                // Validate rec_len: must be 4-byte aligned, at least 8 bytes,
                // and must not extend beyond the block boundary
                if rec_len < 8
                    || (rec_len & 3) != 0
                    || offset + rec_len as usize > self.block_size as usize
                {
                    // Corrupted directory entry detected — skip this block
                    break;
                }

                last_entry_offset = offset;
                last_entry_rec_len = rec_len as usize;
                found_entries = true;

                offset += rec_len as usize;
            }

            // Calculate actual space used by the last entry
            if found_entries {
                // Re-validate last_entry_rec_len before using it for slice arithmetic
                if last_entry_rec_len > self.block_size as usize
                    || last_entry_offset + last_entry_rec_len > self.block_size as usize
                {
                    // Corrupted: rec_len exceeds block boundary — skip this block
                    continue;
                }

                let last_entry =
                    Ext2DirectoryEntryRaw::from_bytes(&block_data[last_entry_offset..])?;
                let actual_last_entry_len = if last_entry.get_inode() == 0 {
                    // ext2: inode=0 marks a deleted entry whose entire rec_len is reclaimable
                    0
                } else {
                    ((8 + last_entry.get_name_len() as usize + 3) / 4) * 4
                };

                // Guard: actual_last_entry_len must not exceed last_entry_rec_len
                if actual_last_entry_len > last_entry_rec_len {
                    continue; // Corrupted entry — skip this block
                }

                let available_space = last_entry_rec_len - actual_last_entry_len;

                if available_space >= entry_total_len {
                    // We have space! Adjust the last entry's rec_len and add our entry

                    if actual_last_entry_len > 0 {
                        // Update last entry's rec_len to its actual size
                        let actual_rec_len_bytes = (actual_last_entry_len as u16).to_le_bytes();
                        block_data[last_entry_offset + 4] = actual_rec_len_bytes[0];
                        block_data[last_entry_offset + 5] = actual_rec_len_bytes[1];
                    }

                    // Add our new entry
                    let new_entry_offset = last_entry_offset + actual_last_entry_len;
                    let remaining_space = last_entry_rec_len - actual_last_entry_len;

                    // Zero the entire region first to prevent stale data from
                    // deleted entries being parsed as phantom directory entries
                    block_data[new_entry_offset..new_entry_offset + remaining_space].fill(0);

                    // Write new entry header
                    let child_inode_bytes = child_inode.to_le_bytes();
                    let rec_len_bytes = (remaining_space as u16).to_le_bytes();

                    block_data[new_entry_offset..new_entry_offset + 4]
                        .copy_from_slice(&child_inode_bytes);
                    block_data[new_entry_offset + 4..new_entry_offset + 6]
                        .copy_from_slice(&rec_len_bytes);
                    block_data[new_entry_offset + 6] = entry_name_len;
                    block_data[new_entry_offset + 7] = ext2_file_type;

                    // Write name
                    block_data
                        [new_entry_offset + 8..new_entry_offset + 8 + entry_name_len as usize]
                        .copy_from_slice(name.as_bytes());

                    // Write the updated block back to disk using cached method
                    self.write_block_cached(block_num, &block_data)?;
                    return Ok(());
                }
            }
        }

        // If we get here, we couldn't find space in existing blocks
        let new_block_num = self.allocate_block()?;
        let mut new_block_data = vec![0u8; self.block_size as usize];

        let child_inode_bytes = child_inode.to_le_bytes();
        let rec_len_bytes = (self.block_size as u16).to_le_bytes();
        new_block_data[0..4].copy_from_slice(&child_inode_bytes);
        new_block_data[4..6].copy_from_slice(&rec_len_bytes);
        new_block_data[6] = entry_name_len;
        new_block_data[7] = ext2_file_type;
        new_block_data[8..8 + entry_name_len as usize].copy_from_slice(name.as_bytes());

        self.write_block_cached(new_block_num, &new_block_data)?;

        let mut parent_dir_inode = self.read_inode(parent_inode)?;
        let logical_block = parent_dir_inode.get_size() as u64 / self.block_size as u64;
        self.set_inode_block(&mut parent_dir_inode, logical_block, new_block_num as u32)?;
        parent_dir_inode.size += self.block_size;
        parent_dir_inode.blocks += (self.block_size / 512).to_le();
        self.write_inode(parent_inode, &parent_dir_inode)?;

        Ok(())
    }

    /// Prepare an in-place '..' rewrite without changing record lengths or
    /// reallocating the directory. The caller holds the moved inode's lock.
    fn directory_parent_update(
        &self,
        inode_number: u32,
        old_parent: u32,
        new_parent: u32,
    ) -> Result<(u64, Vec<u8>), FileSystemError> {
        let inode = self.read_inode(inode_number)?;
        let block = self.get_inode_block(&inode, 0)?;
        if block != 0 {
            let mut data = self.read_block_cached(block)?;
            let mut offset = 0;
            while offset + 8 <= data.len() {
                let entry = Ext2DirectoryEntryRaw::from_bytes(&data[offset..])?;
                let length = usize::from(entry.get_rec_len());
                let name_len = usize::from(entry.get_name_len());
                if length < 8
                    || length & 3 != 0
                    || offset + length > data.len()
                    || name_len > length - 8
                {
                    break;
                }
                if entry.get_inode() == old_parent
                    && name_len == 2
                    && &data[offset + 8..offset + 10] == b".."
                {
                    data[offset..offset + 4].copy_from_slice(&new_parent.to_le_bytes());
                    return Ok((block, data));
                }
                offset += length;
            }
        }
        Err(FileSystemError::new(
            FileSystemErrorKind::InvalidData,
            "Moved ext2 directory has no matching '..' entry",
        ))
    }

    /// Remove a directory entry from a parent directory
    fn remove_directory_entry(
        &self,
        parent_inode: u32,
        name: &String,
    ) -> Result<(), FileSystemError> {
        // Read the parent directory inode
        let parent_dir_inode = self.read_inode(parent_inode)?;

        if !parent_dir_inode.is_dir() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Parent is not a directory",
            ));
        }

        // Search through all directory blocks to find the entry to remove
        let blocks_in_dir = (parent_dir_inode.get_size() as u64 + self.block_size as u64 - 1)
            / self.block_size as u64;

        for block_idx in 0..blocks_in_dir {
            let block_num = self.get_inode_block(&parent_dir_inode, block_idx)?;
            if block_num == 0 {
                continue; // Sparse block
            }

            // Read the directory block using cached method
            let mut block_data = self.read_block_cached(block_num)?;

            // Parse directory entries to find the one to remove
            let mut offset = 0;
            let mut prev_entry_offset = None;

            while offset < self.block_size as usize {
                if offset + 8 > block_data.len() {
                    break;
                }

                let entry = match Ext2DirectoryEntryRaw::from_bytes(&block_data[offset..]) {
                    Ok(entry) => entry,
                    Err(_) => break,
                };

                let rec_len = entry.get_rec_len();
                if rec_len == 0
                    || rec_len < 8
                    || (rec_len & 3) != 0
                    || offset + rec_len as usize > self.block_size as usize
                {
                    break;
                }

                let name_len = entry.get_name_len() as usize;
                if offset + 8 + name_len <= block_data.len() {
                    let entry_name_bytes = &block_data[offset + 8..offset + 8 + name_len];
                    if let Ok(entry_name) = core::str::from_utf8(entry_name_bytes) {
                        if entry_name == *name {
                            if let Some(prev_offset) = prev_entry_offset {
                                let prev_entry =
                                    Ext2DirectoryEntryRaw::from_bytes(&block_data[prev_offset..])?;
                                let new_rec_len = prev_entry.get_rec_len() + rec_len;
                                let new_rec_len_bytes = new_rec_len.to_le_bytes();

                                block_data[prev_offset + 4] = new_rec_len_bytes[0];
                                block_data[prev_offset + 5] = new_rec_len_bytes[1];
                            } else {
                                block_data[offset..offset + 4].fill(0);
                            }

                            block_data[offset..offset + 4].fill(0);
                            block_data[offset + 6] = 0;
                            block_data[offset + 7] = 0;

                            self.write_block_cached(block_num, &block_data)?;
                            return Ok(());
                        }
                    }
                }

                prev_entry_offset = Some(offset);
                offset += rec_len as usize;
            }
        }

        // Entry not found
        Err(FileSystemError::new(
            FileSystemErrorKind::NotFound,
            "Directory entry not found",
        ))
    }

    /// Free an inode and update bitmaps and metadata
    fn free_inode(&self, inode_number: u32) -> Result<(), FileSystemError> {
        self.free_inode_with_dir_accounting(inode_number, true)
    }

    /// `created` inodes have not contributed to the directory count yet. Failed
    /// label initialization must discard their inode, xattr block, and data
    /// blocks without undoing another directory's accounting.
    fn discard_created_inode(&self, inode_number: u32) -> Result<(), FileSystemError> {
        self.free_inode_with_dir_accounting(inode_number, false)
    }

    fn free_inode_with_dir_accounting(
        &self,
        inode_number: u32,
        account_used_directory: bool,
    ) -> Result<(), FileSystemError> {
        self.with_allocation_lock(|| {
            // Read the inode first to get its data blocks and determine if it's a directory
            let inode = self.read_inode(inode_number)?;
            let is_directory = inode.is_dir();
            self.reclaim_xattr_block_for_inode_locked(&inode)?;
            // Truncation may retain blocks beyond EOF. Visit the complete
            // allocated tree, freeing data and its indirect tables post-order.
            self.walk_inode_allocated_blocks(&inode, &mut |_, block, _| {
                self.free_block_unlocked(block)
            })?;

            // Calculate which block group contains this inode
            let group = (inode_number - 1) / self.superblock.get_inodes_per_group();
            let local_inode = (inode_number - 1) % self.superblock.get_inodes_per_group();

            // Read block group descriptor to find inode bitmap location
            let bgd_block = (group * mem::size_of::<Ext2BlockGroupDescriptor>() as u32)
                / self.block_size
                + if self.block_size == 1024 { 2 } else { 1 };
            let bgd_block_sector = self.block_to_sector(bgd_block as u64);

            let request = Box::new(crate::device::block::request::BlockIORequest {
                request_type: crate::device::block::request::BlockIORequestType::Read,
                sector: bgd_block_sector as usize,
                sector_count: (self.block_size / 512) as usize,
                head: 0,
                cylinder: 0,
                buffer: vec![0u8; self.block_size as usize],
            });

            let results = self.block_device.submit_requests(vec![request]);

            let mut bgd_data = if let Some(result) = results.first() {
                match &result.result {
                    Ok(_) => result.request.buffer.clone(),
                    Err(_) => {
                        return Err(FileSystemError::new(
                            FileSystemErrorKind::IoError,
                            "Failed to read block group descriptor",
                        ));
                    }
                }
            } else {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::IoError,
                    "No result from block device read",
                ));
            };

            let bgd_offset =
                (group * mem::size_of::<Ext2BlockGroupDescriptor>() as u32) % self.block_size;
            let mut bgd = Ext2BlockGroupDescriptor::from_bytes(&bgd_data[bgd_offset as usize..])?;

            // Read the inode bitmap
            let inode_bitmap_block = bgd.get_inode_bitmap();
            let bitmap_sector = self.block_to_sector(inode_bitmap_block as u64);

            let request = Box::new(crate::device::block::request::BlockIORequest {
                request_type: crate::device::block::request::BlockIORequestType::Read,
                sector: bitmap_sector as usize,
                sector_count: (self.block_size / 512) as usize,
                head: 0,
                cylinder: 0,
                buffer: vec![0u8; self.block_size as usize],
            });

            let results = self.block_device.submit_requests(vec![request]);

            let mut bitmap_data = if let Some(result) = results.first() {
                match &result.result {
                    Ok(_) => result.request.buffer.clone(),
                    Err(_) => {
                        return Err(FileSystemError::new(
                            FileSystemErrorKind::IoError,
                            "Failed to read inode bitmap",
                        ));
                    }
                }
            } else {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::IoError,
                    "No result from block device read",
                ));
            };

            // Clear the bit for this inode (mark as free)
            let byte_index = (local_inode / 8) as usize;
            let bit_index = (local_inode % 8) as u8;

            if byte_index >= bitmap_data.len() {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::InvalidData,
                    "Inode bitmap index out of bounds",
                ));
            }

            // Clear the bit (0 = free, 1 = used in ext2)
            bitmap_data[byte_index] &= !(1 << bit_index);

            // Write the updated bitmap back to disk
            let write_request = Box::new(crate::device::block::request::BlockIORequest {
                request_type: crate::device::block::request::BlockIORequestType::Write,
                sector: bitmap_sector as usize,
                sector_count: (self.block_size / 512) as usize,
                head: 0,
                cylinder: 0,
                buffer: bitmap_data,
            });

            let write_results = self.block_device.submit_requests(vec![write_request]);

            if let Some(write_result) = write_results.first() {
                match &write_result.result {
                    Ok(_) => {}
                    Err(_) => {
                        return Err(FileSystemError::new(
                            FileSystemErrorKind::IoError,
                            "Failed to write inode to disk",
                        ));
                    }
                }
            } else {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::IoError,
                    "No result from inode write",
                ));
            }

            // Invalidate cached inode bitmap block so subsequent reads see updated bitmap
            self.block_cache.write().remove(inode_bitmap_block as u64);

            // Update block group descriptor statistics
            bgd.set_free_inodes_count(bgd.get_free_inodes_count() + 1);
            if is_directory && account_used_directory {
                bgd.set_used_dirs_count(bgd.get_used_dirs_count().saturating_sub(1));
            }

            // Write updated block group descriptor
            bgd.write_to_bytes(&mut bgd_data[bgd_offset as usize..]);
            let write_bgd_request = Box::new(crate::device::block::request::BlockIORequest {
                request_type: crate::device::block::request::BlockIORequestType::Write,
                sector: bgd_block_sector as usize,
                sector_count: (self.block_size / 512) as usize,
                head: 0,
                cylinder: 0,
                buffer: bgd_data,
            });

            let bgd_write_results = self.block_device.submit_requests(vec![write_bgd_request]);

            if let Some(bgd_write_result) = bgd_write_results.first() {
                match &bgd_write_result.result {
                    Ok(_) => {}
                    Err(_) => {
                        return Err(FileSystemError::new(
                            FileSystemErrorKind::IoError,
                            "Failed to write updated block group descriptor",
                        ));
                    }
                }
            } else {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::IoError,
                    "No response from BGD write",
                ));
            }

            // Invalidate cached BGD block
            self.block_cache.write().remove(bgd_block as u64);

            self.clear_inode_on_disk(inode_number)?;
            self.inode_labels.lock().remove(&inode_number);

            // Update superblock statistics
            self.update_superblock_free_counts(0, 1)?;

            // Remove from inode cache if present
            {
                let mut cache = self.inode_cache.write();
                cache.remove(inode_number);
            }

            Ok(())
        })
    }

    fn clear_inode_on_disk(&self, inode_number: u32) -> Result<(), FileSystemError> {
        let inode = Ext2Inode::empty();
        self.write_inode(inode_number, &inode)?;

        Ok(())
    }

    /// Write the entire content of a file given its inode number
    pub fn write_file_content(
        &self,
        inode_num: u32,
        content: &[u8],
    ) -> Result<(), FileSystemError> {
        profile_scope!("ext2::write_file_content");

        #[cfg(test)]
        crate::println!(
            "[ext2] write_file_content: inode={}, content_len={}",
            inode_num,
            content.len()
        );

        // Read the current inode
        let mut inode = self.read_inode(inode_num)?;
        let old_size = u64::from(inode.get_size());
        let content_size = u32::try_from(content.len()).map_err(|_| {
            FileSystemError::new(
                FileSystemErrorKind::ValueOverflow,
                "ext2 content exceeds the supported 32-bit inode size",
            )
        })?;

        // Calculate the number of blocks needed
        let blocks_needed = if content.is_empty() {
            0
        } else {
            ((content.len() as u64 + self.block_size as u64 - 1) / self.block_size as u64) as u32
        };

        #[cfg(test)]
        crate::println!("[ext2] write_file_content: blocks_needed={}", blocks_needed);

        // Allocate blocks as needed
        let mut block_list = Vec::new();
        let mut new_block_assignments = Vec::new(); // (logical_block_index, block_number)
        new_block_assignments
            .try_reserve_exact(blocks_needed as usize)
            .map_err(|_| {
                FileSystemError::new(
                    FileSystemErrorKind::NoSpace,
                    "Cannot allocate ext2 block assignments",
                )
            })?;
        if blocks_needed > 0 {
            // Use batched block reading to get existing blocks
            block_list = self.get_inode_blocks(&inode, 0, blocks_needed as u64)?;
            let pointers = u64::from(self.block_size / 4);
            let allocation_limit = 12 + pointers + pointers * pointers;
            if block_list
                .iter()
                .enumerate()
                .any(|(logical, block)| logical as u64 >= allocation_limit && *block == 0)
            {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Allocating triple indirect blocks is not supported",
                ));
            }

            // Find contiguous ranges of blocks that need allocation
            let mut allocation_ranges = Vec::new(); // (start_idx, count)
            allocation_ranges
                .try_reserve_exact(blocks_needed as usize)
                .map_err(|_| {
                    FileSystemError::new(
                        FileSystemErrorKind::NoSpace,
                        "Cannot allocate ext2 allocation ranges",
                    )
                })?;
            let mut current_start = None;
            let mut current_count = 0;

            for (block_idx, &existing_block) in block_list.iter().enumerate() {
                if existing_block == 0 {
                    // Need to allocate a new block
                    if current_start.is_none() {
                        current_start = Some(block_idx);
                        current_count = 1;
                    } else {
                        current_count += 1;
                    }
                } else {
                    // Existing block, finalize any current allocation range
                    if let Some(start) = current_start {
                        allocation_ranges.push((start, current_count));
                        current_start = None;
                        current_count = 0;
                    }
                    #[cfg(test)]
                    crate::println!(
                        "[ext2] write_file_content: reusing existing block {} for logical block {}",
                        existing_block,
                        block_idx
                    );
                }
            }

            // Finalize any remaining allocation range
            if let Some(start) = current_start {
                allocation_ranges.push((start, current_count));
            }

            // Perform allocations using multi-block allocation where beneficial
            for (start_idx, count) in allocation_ranges {
                if count >= 3 {
                    // Use multi-block allocation for 3+ blocks for better efficiency
                    #[cfg(test)]
                    crate::println!(
                        "[ext2] write_file_content: using multi-block allocation for {} blocks starting at logical block {}",
                        count,
                        start_idx
                    );

                    let allocated_blocks = self.allocate_blocks_contiguous(count as u32)?;

                    for (i, &block_num) in allocated_blocks.iter().enumerate() {
                        let logical_idx = start_idx + i;
                        new_block_assignments.push((logical_idx as u64, block_num as u32));

                        // Keep logical slots, including holes: compacting the
                        // existing blocks would overwrite later block numbers.
                        block_list[logical_idx] = block_num;

                        #[cfg(test)]
                        crate::println!(
                            "[ext2] write_file_content: multi-allocated block {} for logical block {}",
                            block_num,
                            logical_idx
                        );
                    }
                } else {
                    // Use individual allocation for small ranges
                    for i in 0..count {
                        let logical_idx = start_idx + i;
                        let new_block = self.allocate_block()?;

                        #[cfg(test)]
                        crate::println!(
                            "[ext2] write_file_content: individually allocated block {} for logical block {}",
                            new_block,
                            logical_idx
                        );

                        new_block_assignments.push((logical_idx as u64, new_block as u32));

                        block_list[logical_idx] = new_block;
                    }
                }
            }
        }

        if !new_block_assignments.is_empty() {
            let tables = self.set_inode_blocks_simple_batch(&mut inode, &new_block_assignments)?;
            self.add_inode_allocated_blocks(
                &mut inode,
                new_block_assignments.len() as u32 + tables,
            )?;
        }

        // Write content to blocks using batching
        let mut remaining = content.len();
        let mut content_offset = 0;
        let mut write_blocks = BTreeMap::new();

        for &block_num in block_list.iter() {
            if remaining == 0 {
                break;
            }

            let bytes_to_write = core::cmp::min(remaining, self.block_size as usize);
            let mut block_data = Vec::new();
            block_data
                .try_reserve_exact(self.block_size as usize)
                .map_err(|_| {
                    FileSystemError::new(
                        FileSystemErrorKind::NoSpace,
                        "Cannot allocate ext2 content write buffer",
                    )
                })?;
            block_data.resize(self.block_size as usize, 0);

            // Copy content to block buffer
            block_data[..bytes_to_write]
                .copy_from_slice(&content[content_offset..content_offset + bytes_to_write]);

            #[cfg(test)]
            crate::println!(
                "[ext2] write_file_content: preparing block {} ({} bytes) for batch write",
                block_num,
                bytes_to_write
            );

            // Add to batch write map instead of writing immediately
            write_blocks.insert(block_num, block_data);

            remaining -= bytes_to_write;
            content_offset += bytes_to_write;
            if write_blocks.len() == 64 {
                self.write_blocks_cached(&write_blocks)?;
                write_blocks.clear();
            }
        }

        // Write all content blocks in one batch
        if !write_blocks.is_empty() {
            #[cfg(test)]
            crate::println!(
                "[ext2] write_file_content: batch writing {} content blocks",
                write_blocks.len()
            );
            self.write_blocks_cached(&write_blocks)?;
        }

        // Update inode size, block count, and modification time
        inode.size = content_size.to_le();
        if let Some(time) = current_timestamp() {
            inode.mtime = time.to_le();
            inode.ctime = time.to_le();
        }

        // Write updated inode to disk
        if u64::from(content_size) < old_size {
            self.write_inode_reclaiming_tail(inode_num, &mut inode)?;
        } else {
            self.write_inode(inode_num, &inode)?;
        }

        // Update inode cache with LRU eviction
        {
            let mut cache = self.inode_cache.write();
            cache.insert(inode_num, inode);
        }

        Ok(())
    }

    fn add_inode_allocated_blocks(
        &self,
        inode: &mut Ext2Inode,
        blocks: u32,
    ) -> Result<(), FileSystemError> {
        let sectors = blocks
            .checked_mul(self.block_size / 512)
            .and_then(|added| inode.get_blocks().checked_add(added))
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::ValueOverflow,
                    "ext2 allocated sector count overflow",
                )
            })?;
        inode.blocks = sectors.to_le();
        Ok(())
    }

    /// Finish a truncate under the inode operation lock. Data writes and tail
    /// zeroing are not transactional on I/O errors, but EOF is published last.
    /// Shrinking releases whole blocks beyond EOF; growing a hole allocates none.
    fn truncate_inode_locked(
        &self,
        inode_num: u32,
        old_size: usize,
        new_size: usize,
    ) -> Result<(), FileSystemError> {
        let size = u32::try_from(new_size).map_err(|_| {
            FileSystemError::new(
                FileSystemErrorKind::ValueOverflow,
                "ext2 file exceeds the supported 32-bit inode size",
            )
        })?;
        let mut inode = self.read_inode(inode_num)?;
        if new_size < old_size {
            // Only the surviving partial block needs zeroing. Whole blocks
            // beyond EOF must be detached, not retained as ext2 preallocation.
            self.zero_allocated_file_range(
                &inode,
                new_size as u64,
                (new_size as u64).div_ceil(u64::from(self.block_size)) * u64::from(self.block_size),
            )?;
        } else {
            self.zero_allocated_file_range(&inode, old_size as u64, new_size as u64)?;
        }
        inode.size = size.to_le();
        if let Some(now) = current_timestamp() {
            inode.mtime = now.to_le();
            inode.ctime = now.to_le();
        }
        if new_size < old_size {
            self.write_inode_reclaiming_tail(inode_num, &mut inode)?;
        } else {
            self.write_inode(inode_num, &inode)?;
        }
        self.inode_cache.write().insert(inode_num, inode);
        Ok(())
    }

    /// Publish removed pointers before returning their blocks to the allocator.
    /// The caller holds the inode operation lock; allocation stays serialized
    /// until all data and now-empty indirect tables have been freed.
    /// Partial metadata I/O failure may leak detached allocation, but no bitmap
    /// bit is cleared until every surviving pointer and the inode are written.
    fn write_inode_reclaiming_tail(
        &self,
        inode_num: u32,
        inode: &mut Ext2Inode,
    ) -> Result<(), FileSystemError> {
        self.with_allocation_lock(|| {
            let keep = u64::from(inode.get_size()).div_ceil(u64::from(self.block_size));
            let mut released = Vec::new();
            for logical in 0..12 {
                inode.block[logical] = self.prune_inode_subtree(
                    inode.block[logical],
                    logical as u64,
                    0,
                    keep,
                    &mut released,
                )?;
            }
            let pointers = u64::from(self.block_size / 4);
            let mut logical = 12;
            for depth in 1..=3 {
                let index = 11 + depth as usize;
                inode.block[index] = self.prune_inode_subtree(
                    inode.block[index],
                    logical,
                    depth,
                    keep,
                    &mut released,
                )?;
                logical += pointers.pow(u32::from(depth));
            }
            let sectors = (released.len() as u32)
                .checked_mul(self.block_size / 512)
                .and_then(|removed| inode.get_blocks().checked_sub(removed))
                .ok_or_else(|| {
                    FileSystemError::new(
                        FileSystemErrorKind::InvalidData,
                        "Invalid ext2 allocated sector count",
                    )
                })?;
            inode.blocks = sectors.to_le();
            self.write_inode(inode_num, inode)?;
            for block in released {
                self.free_block_unlocked(block)?;
            }
            Ok(())
        })
    }

    /// Return the surviving on-disk pointer, collecting removed blocks in
    /// post-order. Only the subtree crossing EOF requires pointer-block writes.
    fn prune_inode_subtree(
        &self,
        pointer: u32,
        logical: u64,
        depth: u8,
        keep: u64,
        released: &mut Vec<u32>,
    ) -> Result<u32, FileSystemError> {
        let block = u32::from_le(pointer);
        let pointers = u64::from(self.block_size / 4);
        if block == 0 || logical + pointers.pow(u32::from(depth)) <= keep {
            return Ok(pointer);
        }
        if logical >= keep {
            self.walk_allocated_subtree(pointer, logical, depth, &mut |_, block, _| {
                released.push(block);
                Ok(())
            })?;
            return Ok(0);
        }
        let mut data = self.read_block_cached(u64::from(block))?;
        let span = pointers.pow(u32::from(depth - 1));
        for (index, bytes) in data.chunks_exact_mut(4).enumerate() {
            let child = u32::from_le_bytes(bytes.try_into().unwrap()).to_le();
            let retained = self.prune_inode_subtree(
                child,
                logical + index as u64 * span,
                depth - 1,
                keep,
                released,
            )?;
            bytes.copy_from_slice(&u32::from_le(retained).to_le_bytes());
        }
        if data.iter().all(|byte| *byte == 0) {
            released.push(block);
            Ok(0)
        } else {
            self.write_block_cached(u64::from(block), &data)?;
            Ok(pointer)
        }
    }

    /// Zero only allocated bytes in a range. Walk allocated subtrees rather
    /// than iterating every logical block of a potentially 4 GiB sparse file.
    /// At most 64 data buffers and three indirect tables are live at once.
    fn zero_allocated_file_range(
        &self,
        inode: &Ext2Inode,
        start: u64,
        end: u64,
    ) -> Result<(), FileSystemError> {
        if start >= end {
            return Ok(());
        }
        let block_size = u64::from(self.block_size);
        let mut writes = BTreeMap::new();
        self.walk_inode_allocated_blocks(inode, &mut |logical, block, depth| {
            let offset = logical * block_size;
            if depth != 0 || offset >= end || offset + block_size <= start {
                return Ok(());
            }
            let first = start.saturating_sub(offset) as usize;
            let last = (end - offset).min(block_size) as usize;
            let mut data = if first != 0 || last != self.block_size as usize {
                self.read_block_cached(u64::from(block))?
            } else {
                let mut data = Vec::new();
                data.try_reserve_exact(self.block_size as usize)
                    .map_err(|_| {
                        FileSystemError::new(
                            FileSystemErrorKind::NoSpace,
                            "Cannot allocate ext2 truncate zero buffer",
                        )
                    })?;
                data.resize(self.block_size as usize, 0);
                data
            };
            data[first..last].fill(0);
            writes.insert(u64::from(block), data);
            if writes.len() == 64 {
                self.write_blocks_cached(&writes)?;
                writes.clear();
            }
            Ok(())
        })?;
        if !writes.is_empty() {
            self.write_blocks_cached(&writes)?;
        }
        Ok(())
    }

    /// Visit all allocated data and pointer blocks, including allocation past
    /// EOF. Pointer blocks follow their children so reclamation is post-order.
    /// Inline symlinks and device encodings are not allocation trees.
    fn walk_inode_allocated_blocks<F>(
        &self,
        inode: &Ext2Inode,
        visitor: &mut F,
    ) -> Result<(), FileSystemError>
    where
        F: FnMut(u64, u32, u8) -> Result<(), FileSystemError>,
    {
        let kind = inode.get_mode() & EXT2_S_IFMT;
        if !matches!(kind, EXT2_S_IFREG | EXT2_S_IFDIR | EXT2_S_IFLNK)
            || inode.is_fast_symlink(self.block_size)
        {
            return Ok(());
        }
        for logical in 0..12 {
            self.walk_allocated_subtree(inode.block[logical], logical as u64, 0, visitor)?;
        }
        let pointers = u64::from(self.block_size / 4);
        let mut logical = 12;
        let mut span = pointers;
        for depth in 1..=3 {
            self.walk_allocated_subtree(inode.block[11 + depth as usize], logical, depth, visitor)?;
            logical += span;
            span *= pointers;
        }
        Ok(())
    }

    fn walk_allocated_subtree<F>(
        &self,
        block: u32,
        logical: u64,
        depth: u8,
        visitor: &mut F,
    ) -> Result<(), FileSystemError>
    where
        F: FnMut(u64, u32, u8) -> Result<(), FileSystemError>,
    {
        let block = u32::from_le(block);
        if block == 0 {
            return Ok(());
        }
        if block < self.superblock.get_first_data_block()
            || block >= self.superblock.get_blocks_count()
        {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "ext2 allocation pointer is out of range",
            ));
        }
        if depth != 0 {
            let data = self.read_block_cached(u64::from(block))?;
            let span = u64::from(self.block_size / 4).pow(u32::from(depth - 1));
            for (index, bytes) in data.chunks_exact(4).enumerate() {
                let child = u32::from_le_bytes(bytes.try_into().unwrap());
                self.walk_allocated_subtree(
                    child.to_le(),
                    logical + index as u64 * span,
                    depth - 1,
                    visitor,
                )?;
            }
        }
        visitor(logical, block, depth)
    }

    /// Convert ext2 inode mode to FileType
    pub fn file_type_from_inode(
        &self,
        inode: &Ext2Inode,
        _inode_number: u32,
    ) -> Result<FileType, FileSystemError> {
        let mode = inode.get_mode();
        let file_type_bits = mode & EXT2_S_IFMT;

        match file_type_bits {
            EXT2_S_IFREG => Ok(FileType::RegularFile),
            EXT2_S_IFDIR => Ok(FileType::Directory),
            EXT2_S_IFLNK => {
                // For symlinks, we need to read the target path
                let size = inode.get_size() as usize;

                if inode.is_fast_symlink(self.block_size) {
                    if size > 60 {
                        return Err(FileSystemError::new(
                            FileSystemErrorKind::InvalidData,
                            "Inline symlink target exceeds inode storage",
                        ));
                    }
                    // Fast symlink: target stored in inode.block array
                    // Use safe byte-level access to read the block data
                    let inode_bytes = unsafe {
                        core::slice::from_raw_parts(
                            inode as *const Ext2Inode as *const u8,
                            core::mem::size_of::<Ext2Inode>(),
                        )
                    };
                    // Block array starts at offset 40 in the inode structure
                    let block_start_offset = 40;
                    let block_bytes = &inode_bytes[block_start_offset..block_start_offset + 60];

                    let target_bytes = &block_bytes[..size];
                    let target = String::from_utf8(target_bytes.to_vec()).map_err(|_| {
                        FileSystemError::new(
                            FileSystemErrorKind::InvalidData,
                            "Invalid UTF-8 in fast symlink target",
                        )
                    })?;
                    Ok(FileType::SymbolicLink(target))
                } else {
                    // Slow symlink: target stored in data blocks
                    // For now, return a placeholder - this will be resolved when read_link is called
                    Ok(FileType::SymbolicLink("".to_string()))
                }
            }
            EXT2_S_IFCHR => {
                // Character device
                if let Some((major, minor)) = inode.get_device_info() {
                    let device_info = crate::fs::DeviceFileInfo {
                        device_id: ((major << 8) | minor) as usize,
                        device_type: crate::device::DeviceType::Char,
                    };
                    Ok(FileType::CharDevice(device_info))
                } else {
                    Err(FileSystemError::new(
                        FileSystemErrorKind::InvalidData,
                        "Invalid character device information",
                    ))
                }
            }
            EXT2_S_IFBLK => {
                // Block device
                if let Some((major, minor)) = inode.get_device_info() {
                    let device_info = crate::fs::DeviceFileInfo {
                        device_id: ((major << 8) | minor) as usize,
                        device_type: crate::device::DeviceType::Block,
                    };
                    Ok(FileType::BlockDevice(device_info))
                } else {
                    Err(FileSystemError::new(
                        FileSystemErrorKind::InvalidData,
                        "Invalid block device information",
                    ))
                }
            }
            EXT2_S_IFIFO => Ok(FileType::Pipe),
            EXT2_S_IFSOCK => Ok(FileType::Socket(SocketFileInfo {
                socket_id: crate::fs::UNBOUND_SOCKET_ID,
            })), // Socket ID will be bound at runtime
            _ => Ok(FileType::Unknown),
        }
    }

    /// Free a block and update bitmaps (internal, assumes lock is held)
    fn free_block_unlocked(&self, block_number: u32) -> Result<(), FileSystemError> {
        if block_number == 0 {
            return Ok(()); // Block 0 is not a valid block
        }

        let first_data_block = self.superblock.get_first_data_block();
        if block_number < first_data_block {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Attempted to free a reserved block",
            ));
        }

        let blocks_count = self.superblock.get_blocks_count();
        if block_number >= blocks_count {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Attempted to free an out-of-range block",
            ));
        }

        // Calculate which block group contains this block
        // IMPORTANT: ext2 block bitmap bit 0 corresponds to the first block of the group.
        // Do NOT subtract 1 here, otherwise free() and allocate() will disagree and corrupt the bitmap.
        let blocks_per_group = self.superblock.get_blocks_per_group();
        let adjusted_block = block_number - first_data_block;
        let group = adjusted_block / blocks_per_group;
        let local_block = adjusted_block % blocks_per_group;

        // Read block group descriptor (descriptor table can span multiple blocks)
        let bgd_table_start_block = if self.block_size == 1024 { 2u64 } else { 1u64 };
        let bgd_entry_size = mem::size_of::<Ext2BlockGroupDescriptor>() as u64;
        let bgd_entry_offset_bytes = group as u64 * bgd_entry_size;
        let bgd_block = bgd_table_start_block + (bgd_entry_offset_bytes / self.block_size as u64);
        let bgd_block_sector = self.block_to_sector(bgd_block);

        let request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Read,
            sector: bgd_block_sector as usize,
            sector_count: (self.block_size / 512) as usize,
            head: 0,
            cylinder: 0,
            buffer: vec![0u8; self.block_size as usize],
        });

        let results = self.block_device.submit_requests(vec![request]);

        let mut bgd_data = if let Some(result) = results.first() {
            match &result.result {
                Ok(_) => result.request.buffer.clone(),
                Err(_) => {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to read block group descriptor",
                    ));
                }
            }
        } else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No result from block device read",
            ));
        };

        let bgd_offset = (bgd_entry_offset_bytes % self.block_size as u64) as u32;
        let mut bgd = Ext2BlockGroupDescriptor::from_bytes(&bgd_data[bgd_offset as usize..])?;

        // Read the block bitmap
        let block_bitmap_block = bgd.get_block_bitmap();
        let bitmap_sector = self.block_to_sector(block_bitmap_block as u64);

        let request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Read,
            sector: bitmap_sector as usize,
            sector_count: (self.block_size / 512) as usize,
            head: 0,
            cylinder: 0,
            buffer: vec![0u8; self.block_size as usize],
        });

        let results = self.block_device.submit_requests(vec![request]);

        let mut bitmap_data = if let Some(result) = results.first() {
            match &result.result {
                Ok(_) => result.request.buffer.clone(),
                Err(_) => {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to read block bitmap",
                    ));
                }
            }
        } else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No result from block device read",
            ));
        };

        // Clear the bit for this block (mark as free)
        let byte_index = (local_block / 8) as usize;
        let bit_index = (local_block % 8) as u8;

        if byte_index >= bitmap_data.len() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Block bitmap index out of bounds",
            ));
        }

        // Clear the bit (0 = free, 1 = used in ext2)
        bitmap_data[byte_index] &= !(1 << bit_index);

        // Write the updated bitmap back to disk
        let write_request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Write,
            sector: bitmap_sector as usize,
            sector_count: (self.block_size / 512) as usize,
            head: 0,
            cylinder: 0,
            buffer: bitmap_data,
        });

        let write_results = self.block_device.submit_requests(vec![write_request]);

        if let Some(write_result) = write_results.first() {
            match &write_result.result {
                Ok(_) => {}
                Err(_) => {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to write updated block bitmap",
                    ));
                }
            }
        } else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No response from block bitmap write",
            ));
        }

        // Invalidate cached block bitmap so subsequent reads see updated bitmap
        self.block_cache.write().remove(block_bitmap_block as u64);

        // Update block group descriptor
        bgd.set_free_blocks_count(bgd.get_free_blocks_count() + 1);

        // Write updated block group descriptor
        bgd.write_to_bytes(&mut bgd_data[bgd_offset as usize..]);
        let write_bgd_request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Write,
            sector: bgd_block_sector as usize,
            sector_count: (self.block_size / 512) as usize,
            head: 0,
            cylinder: 0,
            buffer: bgd_data,
        });

        let bgd_write_results = self.block_device.submit_requests(vec![write_bgd_request]);

        if let Some(bgd_write_result) = bgd_write_results.first() {
            match &bgd_write_result.result {
                Ok(_) => {
                    // Update superblock free blocks count
                    self.update_superblock_counts(1, 0, 0)?;
                }
                Err(_) => {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to write updated block group descriptor",
                    ));
                }
            }
        } else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No response from BGD write",
            ));
        }

        // Invalidate cached BGD block
        self.block_cache.write().remove(bgd_block);

        Ok(())
    }

    /// Free a block and update bitmaps
    fn free_block(&self, block_number: u32) -> Result<(), FileSystemError> {
        self.with_allocation_lock(|| self.free_block_unlocked(block_number))
    }

    /// Set the block number for a logical block within an inode
    fn set_inode_block(
        &self,
        inode: &mut Ext2Inode,
        logical_block: u64,
        block_number: u32,
    ) -> Result<(), FileSystemError> {
        profile_scope!("ext2::set_inode_block");
        let blocks_per_indirect = self.block_size / 4; // Each pointer is 4 bytes

        if logical_block < 12 {
            // Direct blocks
            inode.block[logical_block as usize] = block_number;
            Ok(())
        } else if logical_block < 12 + blocks_per_indirect as u64 {
            // Single indirect
            let index = logical_block - 12;

            // If no indirect block exists, allocate one
            if inode.block[12] == 0 {
                let indirect_block = self.allocate_block()? as u32;
                inode.block[12] = indirect_block;

                // Clear the indirect block
                let clear_data = vec![0u8; self.block_size as usize];
                self.write_block_cached(indirect_block as u64, &clear_data)?;
            }

            let indirect_block = inode.block[12];

            // Read the indirect block
            let mut indirect_data = self.read_block_cached(indirect_block as u64)?;

            // Update the block pointer
            let offset = index as usize * 4;
            let block_bytes = block_number.to_le_bytes();
            indirect_data[offset..offset + 4].copy_from_slice(&block_bytes);

            // Write back the indirect block
            self.write_block_cached(indirect_block as u64, &indirect_data)?;
            Ok(())
        } else if logical_block
            < 12 + blocks_per_indirect as u64
                + blocks_per_indirect as u64 * blocks_per_indirect as u64
        {
            // Double indirect
            let offset_in_double = logical_block - 12 - blocks_per_indirect as u64;
            let first_indirect_index = offset_in_double / blocks_per_indirect as u64;
            let second_indirect_index = offset_in_double % blocks_per_indirect as u64;

            // If no double indirect block exists, allocate one
            if inode.block[13] == 0 {
                let double_indirect_block = self.allocate_block()? as u32;
                inode.block[13] = double_indirect_block;

                // Clear the double indirect block
                let clear_data = vec![0u8; self.block_size as usize];
                let clear_request = Box::new(crate::device::block::request::BlockIORequest {
                    request_type: crate::device::block::request::BlockIORequestType::Write,
                    sector: self.block_to_sector(double_indirect_block as u64),
                    sector_count: (self.block_size / 512) as usize,
                    head: 0,
                    cylinder: 0,
                    buffer: clear_data,
                });

                let _results = self.block_device.submit_requests(vec![clear_request]);
            }

            let double_indirect_block = inode.block[13];
            let double_indirect_sector = self.block_to_sector(double_indirect_block as u64);

            // Read the double indirect block
            let request = Box::new(crate::device::block::request::BlockIORequest {
                request_type: crate::device::block::request::BlockIORequestType::Read,
                sector: double_indirect_sector as usize,
                sector_count: (self.block_size / 512) as usize,
                head: 0,
                cylinder: 0,
                buffer: vec![0u8; self.block_size as usize],
            });

            let results = self.block_device.submit_requests(vec![request]);

            let mut double_indirect_data = if let Some(result) = results.first() {
                match &result.result {
                    Ok(_) => result.request.buffer.clone(),
                    Err(_) => {
                        return Err(FileSystemError::new(
                            FileSystemErrorKind::IoError,
                            "Failed to read double indirect block",
                        ));
                    }
                }
            } else {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::IoError,
                    "No result from double indirect block read",
                ));
            };

            // Get or create the first level indirect block
            let mut first_indirect_ptr = u32::from_le_bytes([
                double_indirect_data[first_indirect_index as usize * 4],
                double_indirect_data[first_indirect_index as usize * 4 + 1],
                double_indirect_data[first_indirect_index as usize * 4 + 2],
                double_indirect_data[first_indirect_index as usize * 4 + 3],
            ]);

            if first_indirect_ptr == 0 {
                // Allocate a new first level indirect block
                first_indirect_ptr = self.allocate_block()? as u32;

                // Update the double indirect block
                let first_indirect_bytes = first_indirect_ptr.to_le_bytes();
                let offset = first_indirect_index as usize * 4;
                double_indirect_data[offset..offset + 4].copy_from_slice(&first_indirect_bytes);

                // Write back the double indirect block
                let write_request = Box::new(crate::device::block::request::BlockIORequest {
                    request_type: crate::device::block::request::BlockIORequestType::Write,
                    sector: double_indirect_sector as usize,
                    sector_count: (self.block_size / 512) as usize,
                    head: 0,
                    cylinder: 0,
                    buffer: double_indirect_data.clone(),
                });

                let write_results = self.block_device.submit_requests(vec![write_request]);

                if let Some(write_result) = write_results.first() {
                    match &write_result.result {
                        Ok(_) => {}
                        Err(_) => {
                            return Err(FileSystemError::new(
                                FileSystemErrorKind::IoError,
                                "Failed to write double indirect block",
                            ));
                        }
                    }
                } else {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "No response from double indirect block write",
                    ));
                }

                // Clear the new first level indirect block
                let clear_data = vec![0u8; self.block_size as usize];
                let clear_request = Box::new(crate::device::block::request::BlockIORequest {
                    request_type: crate::device::block::request::BlockIORequestType::Write,
                    sector: self.block_to_sector(first_indirect_ptr as u64),
                    sector_count: (self.block_size / 512) as usize,
                    head: 0,
                    cylinder: 0,
                    buffer: clear_data,
                });

                let _results = self.block_device.submit_requests(vec![clear_request]);
            }

            // Read the first level indirect block
            let first_indirect_sector = self.block_to_sector(first_indirect_ptr as u64);
            let request = Box::new(crate::device::block::request::BlockIORequest {
                request_type: crate::device::block::request::BlockIORequestType::Read,
                sector: first_indirect_sector as usize,
                sector_count: (self.block_size / 512) as usize,
                head: 0,
                cylinder: 0,
                buffer: vec![0u8; self.block_size as usize],
            });

            let results = self.block_device.submit_requests(vec![request]);

            let mut first_indirect_data = if let Some(result) = results.first() {
                match &result.result {
                    Ok(_) => result.request.buffer.clone(),
                    Err(_) => {
                        return Err(FileSystemError::new(
                            FileSystemErrorKind::IoError,
                            "Failed to read first level indirect block",
                        ));
                    }
                }
            } else {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::IoError,
                    "No result from first level indirect block read",
                ));
            };

            // Update the block pointer in the first level indirect block
            let offset = second_indirect_index as usize * 4;
            let block_bytes = block_number.to_le_bytes();
            first_indirect_data[offset..offset + 4].copy_from_slice(&block_bytes);

            // Write back the first level indirect block
            let write_request = Box::new(crate::device::block::request::BlockIORequest {
                request_type: crate::device::block::request::BlockIORequestType::Write,
                sector: first_indirect_sector as usize,
                sector_count: (self.block_size / 512) as usize,
                head: 0,
                cylinder: 0,
                buffer: first_indirect_data,
            });

            let write_results = self.block_device.submit_requests(vec![write_request]);

            if let Some(write_result) = write_results.first() {
                match &write_result.result {
                    Ok(_) => Ok(()),
                    Err(_) => Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to write first level indirect block",
                    )),
                }
            } else {
                Err(FileSystemError::new(
                    FileSystemErrorKind::IoError,
                    "No response from first level indirect block write",
                ))
            }
        } else {
            // Triple indirect blocks - not implemented yet
            Err(FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Triple indirect blocks not yet supported",
            ))
        }
    }

    /// Set multiple inode blocks efficiently by batching operations for Single Indirect blocks
    fn set_inode_blocks_simple_batch(
        &self,
        inode: &mut Ext2Inode,
        assignments: &[(u64, u32)],
    ) -> Result<u32, FileSystemError> {
        profile_scope!("ext2::set_inode_blocks_simple_batch");

        let blocks_per_indirect = self.block_size / 4;
        let max_blocks = 12
            + u64::from(blocks_per_indirect)
            + u64::from(blocks_per_indirect) * u64::from(blocks_per_indirect);
        if assignments
            .iter()
            .any(|(logical, _)| *logical >= max_blocks)
        {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Allocating triple indirect blocks is not supported",
            ));
        }
        let mut indirect_blocks_cache = alloc::collections::BTreeMap::new();
        let mut double_indirect_cache = alloc::collections::BTreeMap::new();
        let mut _batched_writes = 0;
        let mut new_indirect_blocks = Vec::new();

        // PRE-ALLOCATE: Calculate needed indirect blocks and allocate in batch
        let mut needed_indirect_blocks = 0u32;
        let mut needed_first_level_indirects = alloc::collections::BTreeSet::new();
        let mut need_single_indirect = false;
        let mut need_double_indirect = false;
        let existing_double = if inode.block[13] != 0 {
            Some(self.read_block_cached(inode.block[13] as u64)?)
        } else {
            None
        };

        for &(logical_block, _) in assignments {
            if logical_block >= 12 && logical_block < 12 + blocks_per_indirect as u64 {
                if inode.block[12] == 0 {
                    need_single_indirect = true;
                }
            } else if logical_block >= 12 + blocks_per_indirect as u64 {
                if inode.block[13] == 0 {
                    need_double_indirect = true;
                }

                // Calculate which first-level indirect blocks we need
                let double_base = 12 + blocks_per_indirect as u64;
                let double_offset = logical_block - double_base;
                let first_indirect_index = double_offset / blocks_per_indirect as u64;
                if first_indirect_index < blocks_per_indirect as u64 {
                    let pointer = existing_double.as_ref().map_or(0, |data| {
                        let offset = first_indirect_index as usize * 4;
                        u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
                    });
                    // Existing first-level tables need only a pointer update.
                    // Reserving one again leaks a block on every later flush.
                    if pointer == 0 {
                        needed_first_level_indirects.insert(first_indirect_index);
                    }
                }
            }
        }

        // Count total needed indirect blocks
        if need_single_indirect {
            needed_indirect_blocks += 1;
        }
        if need_double_indirect {
            needed_indirect_blocks += 1;
        }
        needed_indirect_blocks += needed_first_level_indirects.len() as u32;

        // Batch allocate all needed indirect blocks
        let allocated_indirect_blocks = if needed_indirect_blocks > 0 {
            #[cfg(test)]
            crate::println!(
                "[ext2] set_inode_blocks_simple_batch: Pre-allocating {} indirect blocks",
                needed_indirect_blocks
            );
            self.allocate_blocks_contiguous(needed_indirect_blocks)?
        } else {
            Vec::new()
        };

        let mut indirect_block_index = 0;

        for &(logical_block, block_number) in assignments {
            // crate::println!("[ext2] DEBUG: Processing assignment: logical_block={}, block_number={}", logical_block, block_number);

            if logical_block < 12 {
                // Direct blocks - immediate update
                inode.block[logical_block as usize] = block_number;
            } else if logical_block < 12 + blocks_per_indirect as u64 {
                // Single indirect blocks - batch these
                let index = logical_block - 12;

                // Ensure indirect block exists
                if inode.block[12] == 0 {
                    let indirect_block = if indirect_block_index < allocated_indirect_blocks.len() {
                        let block = allocated_indirect_blocks[indirect_block_index] as u32;
                        indirect_block_index += 1;
                        block
                    } else {
                        return Err(FileSystemError::new(
                            FileSystemErrorKind::NoSpace,
                            "Not enough pre-allocated indirect blocks",
                        ));
                    };

                    inode.block[12] = indirect_block;
                    new_indirect_blocks.push(indirect_block);
                    indirect_blocks_cache
                        .insert(indirect_block, vec![0u8; self.block_size as usize]);
                }

                let indirect_block = inode.block[12];

                // Cache the indirect block data
                if !indirect_blocks_cache.contains_key(&indirect_block) {
                    if new_indirect_blocks.contains(&indirect_block) {
                        // New block, start with zeros
                        indirect_blocks_cache
                            .insert(indirect_block, vec![0u8; self.block_size as usize]);
                    } else {
                        // Existing block, read from disk
                        // crate::println!("[ext2] DEBUG: Reading indirect block {} for caching", indirect_block);
                        let data = self.read_block_cached(indirect_block as u64)?;
                        indirect_blocks_cache.insert(indirect_block, data);
                    }
                }

                // Update in cache
                if let Some(indirect_data) = indirect_blocks_cache.get_mut(&indirect_block) {
                    let offset = index as usize * 4;
                    let block_bytes = block_number.to_le_bytes();
                    indirect_data[offset..offset + 4].copy_from_slice(&block_bytes);
                    _batched_writes += 1;
                }
            } else if logical_block
                < 12 + blocks_per_indirect as u64
                    + blocks_per_indirect as u64 * blocks_per_indirect as u64
            {
                // Double indirect blocks - OPTIMIZE THIS TOO!
                let double_base = 12 + blocks_per_indirect as u64;

                // Check for underflow before calculation
                if logical_block < double_base {
                    crate::println!(
                        "[ext2] ERROR: Double indirect block calculation would underflow: logical_block={}, double_base={}",
                        logical_block,
                        double_base
                    );
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::InvalidData,
                        "Double indirect block calculation underflow",
                    ));
                }

                let double_offset = logical_block - double_base;
                let first_indirect_index = double_offset / blocks_per_indirect as u64;
                let second_indirect_index = double_offset % blocks_per_indirect as u64;

                // crate::println!("[ext2] DEBUG: Double indirect calculation: logical_block={}, double_offset={}, first_idx={}, second_idx={}",
                //                       logical_block, double_offset, first_indirect_index, second_indirect_index);

                // Ensure double indirect block exists
                if inode.block[13] == 0 {
                    let double_indirect_block =
                        if indirect_block_index < allocated_indirect_blocks.len() {
                            let block = allocated_indirect_blocks[indirect_block_index] as u32;
                            indirect_block_index += 1;
                            block
                        } else {
                            return Err(FileSystemError::new(
                                FileSystemErrorKind::NoSpace,
                                "Not enough pre-allocated double indirect blocks",
                            ));
                        };

                    inode.block[13] = double_indirect_block;
                    new_indirect_blocks.push(double_indirect_block);
                    double_indirect_cache
                        .insert(double_indirect_block, vec![0u8; self.block_size as usize]);
                }

                let double_indirect_block = inode.block[13];

                // Cache double indirect block
                if !double_indirect_cache.contains_key(&double_indirect_block) {
                    if new_indirect_blocks.contains(&double_indirect_block) {
                        double_indirect_cache
                            .insert(double_indirect_block, vec![0u8; self.block_size as usize]);
                    } else {
                        // crate::println!("[ext2] DEBUG: Reading double indirect block {} for caching", double_indirect_block);
                        let data = self.read_block_cached(double_indirect_block as u64)?;
                        double_indirect_cache.insert(double_indirect_block, data);
                    }
                }

                // Get first level indirect block pointer
                let first_indirect_ptr =
                    if let Some(double_data) = double_indirect_cache.get(&double_indirect_block) {
                        let ptr_offset = first_indirect_index as usize * 4;
                        u32::from_le_bytes([
                            double_data[ptr_offset],
                            double_data[ptr_offset + 1],
                            double_data[ptr_offset + 2],
                            double_data[ptr_offset + 3],
                        ])
                    } else {
                        0
                    };

                // Allocate first level indirect block if needed
                let first_indirect_block = if first_indirect_ptr == 0 {
                    let new_block = if indirect_block_index < allocated_indirect_blocks.len() {
                        let block = allocated_indirect_blocks[indirect_block_index] as u32;
                        indirect_block_index += 1;
                        block
                    } else {
                        return Err(FileSystemError::new(
                            FileSystemErrorKind::NoSpace,
                            "Not enough pre-allocated first-level indirect blocks",
                        ));
                    };

                    new_indirect_blocks.push(new_block);

                    // Update double indirect block in cache
                    if let Some(double_data) = double_indirect_cache.get_mut(&double_indirect_block)
                    {
                        let ptr_offset = first_indirect_index as usize * 4;
                        let block_bytes = new_block.to_le_bytes();
                        double_data[ptr_offset..ptr_offset + 4].copy_from_slice(&block_bytes);
                    }

                    // Initialize first level block cache
                    indirect_blocks_cache.insert(new_block, vec![0u8; self.block_size as usize]);
                    new_block
                } else {
                    first_indirect_ptr
                };

                // Cache first level indirect block if not already cached
                if !indirect_blocks_cache.contains_key(&first_indirect_block) {
                    if new_indirect_blocks.contains(&first_indirect_block) {
                        indirect_blocks_cache
                            .insert(first_indirect_block, vec![0u8; self.block_size as usize]);
                    } else {
                        // crate::println!("[ext2] DEBUG: Reading first-level indirect block {} for caching", first_indirect_block);
                        let data = self.read_block_cached(first_indirect_block as u64)?;
                        indirect_blocks_cache.insert(first_indirect_block, data);
                    }
                }

                // Update first level indirect block in cache
                if let Some(indirect_data) = indirect_blocks_cache.get_mut(&first_indirect_block) {
                    let offset = second_indirect_index as usize * 4;
                    let block_bytes = block_number.to_le_bytes();
                    indirect_data[offset..offset + 4].copy_from_slice(&block_bytes);
                    _batched_writes += 1;
                }
            } else {
                // Triple indirect and beyond - fall back to individual calls
                // crate::println!("[ext2] DEBUG: Fallback to individual set_inode_block for logical_block {} (triple indirect)", logical_block);
                self.set_inode_block(inode, logical_block, block_number)?;
            }
        }

        // Write back all cached indirect blocks at once using batched write
        let total_indirect_blocks = indirect_blocks_cache.len() + double_indirect_cache.len();
        if total_indirect_blocks > 0 {
            let mut write_blocks = BTreeMap::new();

            // Add single and first-level indirect blocks
            for (block_num, data) in indirect_blocks_cache {
                // crate::println!("[ext2] DEBUG: Adding indirect block {} to write batch", block_num);
                if block_num as u64 > (1u64 << 32) {
                    // crate::println!("[ext2] ERROR: Invalid indirect block number: {}", block_num);
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::InvalidData,
                        "Invalid indirect block number",
                    ));
                }
                write_blocks.insert(block_num as u64, data);
            }

            // Add double indirect blocks
            for (block_num, data) in double_indirect_cache {
                // crate::println!("[ext2] DEBUG: Adding double indirect block {} to write batch", block_num);
                if block_num as u64 > (1u64 << 32) {
                    // crate::println!("[ext2] ERROR: Invalid double indirect block number: {}", block_num);
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::InvalidData,
                        "Invalid double indirect block number",
                    ));
                }
                write_blocks.insert(block_num as u64, data);
            }

            // crate::println!("[ext2] DEBUG: Batch writing {} indirect blocks (single + double indirect)", write_blocks.len());
            self.write_blocks_cached(&write_blocks)?;
        }

        // crate::println!("[ext2] set_inode_blocks_simple_batch: completed {} assignments, {} batched writes",
        //     assignments.len(), batched_writes);
        Ok(needed_indirect_blocks)
    }

    /// Update group descriptor on disk
    /// Locate descriptors beyond the first descriptor-table block as well.
    fn read_group_descriptor(
        &self,
        group: u32,
    ) -> Result<Ext2BlockGroupDescriptor, FileSystemError> {
        let offset = u64::from(group) * mem::size_of::<Ext2BlockGroupDescriptor>() as u64;
        let start = if self.block_size == 1024 { 2 } else { 1 };
        let block = start + offset / u64::from(self.block_size);
        let data = self.read_blocks(&[block], false)?;
        Ext2BlockGroupDescriptor::from_bytes(
            &data[0][(offset % u64::from(self.block_size)) as usize..],
        )
    }

    fn update_group_descriptor(
        &self,
        group: u32,
        bgd: &Ext2BlockGroupDescriptor,
    ) -> Result<(), FileSystemError> {
        let bgd_block = (group * mem::size_of::<Ext2BlockGroupDescriptor>() as u32)
            / self.block_size
            + if self.block_size == 1024 { 2 } else { 1 };
        let bgd_block_sector = self.block_to_sector(bgd_block as u64);

        let request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Read,
            sector: bgd_block_sector as usize,
            sector_count: (self.block_size / 512) as usize,
            head: 0,
            cylinder: 0,
            buffer: vec![0u8; self.block_size as usize],
        });

        let results = self.block_device.submit_requests(vec![request]);

        let mut bgd_data = if let Some(result) = results.first() {
            match &result.result {
                Ok(_) => result.request.buffer.clone(),
                Err(_) => {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to read block group descriptor block",
                    ));
                }
            }
        } else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No result from block device read",
            ));
        };

        let bgd_offset =
            (group * mem::size_of::<Ext2BlockGroupDescriptor>() as u32) % self.block_size;
        bgd.write_to_bytes(&mut bgd_data[bgd_offset as usize..]);

        let write_request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Write,
            sector: bgd_block_sector as usize,
            sector_count: (self.block_size / 512) as usize,
            head: 0,
            cylinder: 0,
            buffer: bgd_data,
        });

        let write_results = self.block_device.submit_requests(vec![write_request]);

        if let Some(write_result) = write_results.first() {
            match &write_result.result {
                Ok(_) => Ok(()),
                Err(_) => Err(FileSystemError::new(
                    FileSystemErrorKind::IoError,
                    "Failed to write updated block group descriptor",
                )),
            }
        } else {
            Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No response from BGD write",
            ))
        }
    }

    /// Update superblock counts (blocks, inodes, directories)
    fn update_superblock_counts(
        &self,
        block_delta: i32,
        inode_delta: i32,
        _dir_delta: i32,
    ) -> Result<(), FileSystemError> {
        // Read superblock
        let request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Read,
            sector: 2,
            sector_count: 2,
            head: 0,
            cylinder: 0,
            buffer: vec![0u8; 1024],
        });

        let results = self.block_device.submit_requests(vec![request]);

        let mut superblock_data = if let Some(result) = results.first() {
            match &result.result {
                Ok(_) => result.request.buffer.clone(),
                Err(_) => {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "Failed to read superblock",
                    ));
                }
            }
        } else {
            return Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No result from superblock read",
            ));
        };

        // Update counts
        if block_delta != 0 {
            let current = u32::from_le_bytes([
                superblock_data[12],
                superblock_data[13],
                superblock_data[14],
                superblock_data[15],
            ]);
            let new_count = if block_delta < 0 {
                current.saturating_sub((-block_delta) as u32)
            } else {
                current.saturating_add(block_delta as u32)
            };
            let bytes = new_count.to_le_bytes();
            superblock_data[12..16].copy_from_slice(&bytes);

            // Debug: Updated free_blocks_count (disabled to reduce log noise)
            // crate::println!("EXT2: Updated free_blocks_count: {} -> {} (delta: {})",
            //                       current, new_count, block_delta);
        }

        if inode_delta != 0 {
            let current = u32::from_le_bytes([
                superblock_data[16],
                superblock_data[17],
                superblock_data[18],
                superblock_data[19],
            ]);
            let new_count = if inode_delta < 0 {
                current.saturating_sub((-inode_delta) as u32)
            } else {
                current.saturating_add(inode_delta as u32)
            };
            let bytes = new_count.to_le_bytes();
            superblock_data[16..20].copy_from_slice(&bytes);

            // Debug: Updated free_inodes_count (disabled to reduce log noise)
            // crate::println!("EXT2: Updated free_inodes_count: {} -> {} (delta: {})",
            //                       current, new_count, inode_delta);
        }

        // Write back superblock
        let write_request = Box::new(crate::device::block::request::BlockIORequest {
            request_type: crate::device::block::request::BlockIORequestType::Write,
            sector: 2,
            sector_count: 2,
            head: 0,
            cylinder: 0,
            buffer: superblock_data,
        });

        let write_results = self.block_device.submit_requests(vec![write_request]);

        if let Some(write_result) = write_results.first() {
            match &write_result.result {
                Ok(_) => {
                    // Debug: Superblock successfully updated (disabled to reduce log noise)
                    // crate::println!("EXT2: Superblock successfully updated");
                    Ok(())
                }
                Err(_) => Err(FileSystemError::new(
                    FileSystemErrorKind::IoError,
                    "Failed to write updated superblock",
                )),
            }
        } else {
            Err(FileSystemError::new(
                FileSystemErrorKind::IoError,
                "No response from superblock write",
            ))
        }
    }

    /// Update superblock free counts (blocks and inodes)
    fn update_superblock_free_counts(
        &self,
        block_delta: i32,
        inode_delta: i32,
    ) -> Result<(), FileSystemError> {
        self.update_superblock_counts(block_delta, inode_delta, 0)
    }

    /// Read multiple filesystem blocks with improved LRU cache and batching
    /// Optimized for fast path when all blocks are cached
    fn read_blocks_cached(&self, block_nums: &[u64]) -> Result<Vec<Vec<u8>>, FileSystemError> {
        self.read_blocks(block_nums, true)
    }

    /// Submit contiguous block ranges. File-page fills bypass this cache;
    /// inode tables, indirect maps and directory blocks retain it.
    fn read_blocks(
        &self,
        block_nums: &[u64],
        cache_blocks: bool,
    ) -> Result<Vec<Vec<u8>>, FileSystemError> {
        profile_scope!("ext2::read_blocks_cached");

        // Fast path: if only one block, try cache-only first
        if cache_blocks && block_nums.len() == 1 {
            let block_num = block_nums[0];
            let cache = self.block_cache.read();
            if let Some(data) = cache.get(block_num) {
                return Ok(vec![data]);
            }
            drop(cache);
        }

        // Slower path: multiple blocks or cache miss
        let mut results = Vec::with_capacity(block_nums.len());
        let mut missing_blocks = Vec::new();
        let cache = cache_blocks.then(|| self.block_cache.read());

        // Check cache for existing blocks, maintain order
        for &block_num in block_nums {
            if let Some(data) = cache.as_ref().and_then(|cache| cache.get(block_num)) {
                results.push((block_num, data));
            } else {
                missing_blocks.push(block_num);
                results.push((block_num, Vec::new())); // Placeholder
            }
        }

        // Drop the lock before I/O
        drop(cache);

        // If all blocks were cached, return immediately
        if missing_blocks.is_empty() {
            return Ok(results.into_iter().map(|(_, data)| data).collect());
        }

        if !missing_blocks.is_empty() {
            // Sort missing blocks to find contiguous ranges
            missing_blocks.sort();

            // Store information about each request range for later processing
            let mut request_ranges = Vec::new();
            let mut requests = Vec::new();

            let mut i = 0;
            while i < missing_blocks.len() {
                let start_block = missing_blocks[i];
                let mut count = 1;

                // Count consecutive blocks
                while i + count < missing_blocks.len()
                    && start_block
                        .checked_add(count as u64)
                        .is_some_and(|next| missing_blocks[i + count] == next)
                {
                    count += 1;
                }

                let start_sector = self.block_to_sector(start_block);
                let sectors_per_block =
                    usize::try_from(self.sectors_per_block()).map_err(|_| {
                        FileSystemError::new(
                            FileSystemErrorKind::DeviceError,
                            "Sector count does not fit the platform address size",
                        )
                    })?;
                let block_size = self.block_size as usize;
                let num_sectors = count.checked_mul(sectors_per_block).ok_or_else(|| {
                    FileSystemError::new(
                        FileSystemErrorKind::DeviceError,
                        "Block request sector count overflow",
                    )
                })?;
                let buffer_size = count.checked_mul(block_size).ok_or_else(|| {
                    FileSystemError::new(
                        FileSystemErrorKind::DeviceError,
                        "Block request byte count overflow",
                    )
                })?;

                let request = Box::new(crate::device::block::request::BlockIORequest {
                    request_type: crate::device::block::request::BlockIORequestType::Read,
                    sector: start_sector,
                    sector_count: num_sectors,
                    head: 0,
                    cylinder: 0,
                    buffer: vec![0u8; buffer_size],
                });

                // Store range info for later processing
                request_ranges.push((start_block, count));

                requests.push(request);
                i += count; // Move to the next non-consecutive block
            }

            // Submit only this caller's requests as one isolated batch.
            let read_results = self.block_device.submit_requests(requests);

            // Validate that we got the expected number of results
            if read_results.len() != request_ranges.len() {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::DeviceError,
                    "Mismatch between requested and received block count",
                ));
            }

            // Process results and update cache
            let mut cache = cache_blocks.then(|| self.block_cache.write());
            let mut missing_data = HashMap::new();

            for (result_idx, result) in read_results.iter().enumerate() {
                if result.result.is_err() {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::DeviceError,
                        "Failed to read blocks from device",
                    ));
                }

                let (start_block, count) = request_ranges[result_idx];
                let data = &result.request.buffer;

                // A successful block request must return exactly the requested
                // bytes. Padding a short transfer fabricates filesystem data
                // and then makes that corruption persistent in the cache.
                let expected_size =
                    count.checked_mul(self.block_size as usize).ok_or_else(|| {
                        FileSystemError::new(
                            FileSystemErrorKind::DeviceError,
                            "Block result byte count overflow",
                        )
                    })?;
                if data.len() != expected_size {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::DeviceError,
                        "Block device returned an incorrect byte count",
                    ));
                }

                for j in 0..count {
                    let current_block = start_block.checked_add(j as u64).ok_or_else(|| {
                        FileSystemError::new(
                            FileSystemErrorKind::DeviceError,
                            "Block number overflow while filling cache",
                        )
                    })?;
                    let offset = j.checked_mul(self.block_size as usize).ok_or_else(|| {
                        FileSystemError::new(
                            FileSystemErrorKind::DeviceError,
                            "Block buffer offset overflow",
                        )
                    })?;
                    let end_offset =
                        offset
                            .checked_add(self.block_size as usize)
                            .ok_or_else(|| {
                                FileSystemError::new(
                                    FileSystemErrorKind::DeviceError,
                                    "Block buffer end offset overflow",
                                )
                            })?;

                    let block_data = data[offset..end_offset].to_vec();
                    if let Some(cache) = cache.as_mut() {
                        cache.insert(current_block, block_data.clone());
                    }
                    missing_data.insert(current_block, block_data);
                }
            }

            // Update results with missing data
            for i in 0..results.len() {
                let (block_num, ref data) = results[i];
                if data.is_empty() {
                    // This was a placeholder for missing block
                    if let Some(fetched_data) = missing_data.get(&block_num) {
                        results[i] = (block_num, fetched_data.clone());
                    }
                }
            }
        }

        // Return results in the order of original block_nums, extracting data only
        let result: Vec<Vec<u8>> = results.into_iter().map(|(_, data)| data).collect();

        #[cfg(test)]
        unsafe {
            static mut CALL_COUNT: u64 = 0;
            CALL_COUNT += 1;
            // Print cache stats periodically (every 100th call)
            if CALL_COUNT % 100 == 0 {
                let cache = self.block_cache.read();
                cache.print_stats("Block");
            }
        }

        Ok(result)
    }

    /// Write multiple filesystem blocks with write-through to device and cache update
    fn write_blocks_cached(&self, blocks: &BTreeMap<u64, Vec<u8>>) -> Result<(), FileSystemError> {
        profile_scope!("ext2::write_blocks_cached");

        if blocks.is_empty() {
            return Ok(());
        }

        #[cfg(test)]
        crate::println!(
            "[ext2] write_blocks_cached: {} blocks to write",
            blocks.len()
        );

        // Validate every write before constructing a device request. Filesystem
        // metadata must never turn into a kernel panic or a short block write.
        for (block_num, data) in blocks.iter() {
            if *block_num >= (1u64 << 32) {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::DeviceError,
                    "Invalid block number in write request",
                ));
            }
            if data.len() != self.block_size as usize {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::DeviceError,
                    "Write buffer does not contain exactly one filesystem block",
                ));
            }
        }

        let mut sorted_blocks: Vec<_> = blocks.iter().collect();
        sorted_blocks.sort_by_key(|(k, _)| *k);

        // Store information about each request range for later processing
        let mut request_ranges = Vec::new();
        let mut requests = Vec::new();

        let mut i = 0;
        while i < sorted_blocks.len() {
            let start_block = *sorted_blocks[i].0;
            let mut count = 1;
            let mut data_to_write = sorted_blocks[i].1.clone();

            // Count consecutive blocks and combine their data
            while i + count < sorted_blocks.len()
                && start_block
                    .checked_add(count as u64)
                    .is_some_and(|next| *sorted_blocks[i + count].0 == next)
            {
                data_to_write.extend_from_slice(sorted_blocks[i + count].1);
                count += 1;
            }

            let start_sector = self.block_to_sector(start_block);
            let sectors_per_block = usize::try_from(self.sectors_per_block()).map_err(|_| {
                FileSystemError::new(
                    FileSystemErrorKind::DeviceError,
                    "Sector count does not fit the platform address size",
                )
            })?;
            let num_sectors = count.checked_mul(sectors_per_block).ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::DeviceError,
                    "Block write sector count overflow",
                )
            })?;

            let request = Box::new(crate::device::block::request::BlockIORequest {
                request_type: crate::device::block::request::BlockIORequestType::Write,
                sector: start_sector,
                sector_count: num_sectors,
                head: 0,
                cylinder: 0,
                buffer: data_to_write,
            });

            // Store range info for later processing
            request_ranges.push((start_block, count));

            requests.push(request);
            i += count; // Move to the next non-consecutive block
        }

        // Process all enqueued requests in one batch
        #[cfg(test)]
        crate::println!(
            "[ext2] write_blocks_cached: Processing {} requests in batch",
            request_ranges.len()
        );
        let write_results = self.block_device.submit_requests(requests);

        // Validate that we got the expected number of results
        if write_results.len() != request_ranges.len() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::DeviceError,
                "Mismatch between requested and received write count",
            ));
        }

        // Check for any write errors and update cache
        let mut cache = self.block_cache.write();
        for (result_idx, result) in write_results.iter().enumerate() {
            if result.result.is_err() {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::DeviceError,
                    "Failed to write blocks to device",
                ));
            }

            let (start_block, count) = request_ranges[result_idx];

            // Invalidate cache for successfully written blocks (write-through cache)
            // No need to update cache with written data since it's already on disk
            for j in 0..count {
                let current_block = start_block.checked_add(j as u64).ok_or_else(|| {
                    FileSystemError::new(
                        FileSystemErrorKind::DeviceError,
                        "Block number overflow while invalidating cache",
                    )
                })?;
                cache.remove(current_block);
            }
        }

        Ok(())
    }

    /// Sectors per filesystem block
    fn sectors_per_block(&self) -> u64 {
        (self.block_size as u64) / 512
    }

    /// Convert ext2 block number to starting sector index
    fn block_to_sector(&self, block_num: u64) -> usize {
        if block_num >= (1u64 << 32) {
            return usize::MAX;
        }
        block_num
            .checked_mul(self.sectors_per_block())
            .and_then(|sector| usize::try_from(sector).ok())
            .unwrap_or(usize::MAX)
    }

    /// Read one filesystem block with LRU cache
    fn read_block_cached(&self, block_num: u64) -> Result<Vec<u8>, FileSystemError> {
        // Use the batched read_blocks_cached for efficiency
        let blocks = self.read_blocks_cached(&[block_num])?;
        if let Some(block_data) = blocks.into_iter().next() {
            Ok(block_data)
        } else {
            Err(FileSystemError::new(
                FileSystemErrorKind::DeviceError,
                "Failed to read single block",
            ))
        }
    }

    /// Write one filesystem block with write-through to device and cache update
    fn write_block_cached(&self, block_num: u64, data: &[u8]) -> Result<(), FileSystemError> {
        // Note: This is just a wrapper around write_blocks_cached, no separate profiling
        // to avoid double counting in profiler
        self.write_blocks_cached(&BTreeMap::from([(block_num, data.to_vec())]))
    }

    /// Print cache statistics for debugging
    pub fn print_cache_stats(&self) {
        let inode_cache = self.inode_cache.read();
        let block_cache = self.block_cache.read();

        // inode_cache.print_stats("Inode");
        // block_cache.print_stats("Block");
    }
}

impl FileSystemOperations for Ext2FileSystem {
    fn preserves_creation_access(&self) -> bool {
        true
    }

    fn supports_retained_node_identity(&self) -> bool {
        true
    }

    fn fs_id(&self) -> FileSystemId {
        self.fs_id
    }

    fn lookup(
        &self,
        parent: &Arc<dyn VfsNode>,
        name: &String,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        // Cast parent to Ext2Node
        let ext2_parent = parent.as_any().downcast_ref::<Ext2Node>().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::InvalidOperation,
                "Parent node is not an Ext2Node",
            )
        })?;

        let parent_lock = self.get_inode_lock(ext2_parent.inode_number());
        let _parent_guard = parent_lock.lock();
        self.lookup_locked(ext2_parent, name)
    }

    fn readdir(
        &self,
        node: &Arc<dyn VfsNode>,
    ) -> Result<Vec<DirectoryEntryInternal>, FileSystemError> {
        // Cast node to Ext2Node
        let ext2_node = node.as_any().downcast_ref::<Ext2Node>().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::InvalidOperation,
                "Node is not an Ext2Node",
            )
        })?;

        // Read inode
        let inode = self.read_inode(ext2_node.inode_number())?;

        // Ensure this is a directory
        if inode.mode & EXT2_S_IFMT != EXT2_S_IFDIR {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Node is not a directory",
            ));
        }

        // Read directory entries
        let entries = self.read_directory_entries(&inode)?;

        // Convert to internal format
        let mut result = Vec::new();
        for entry in entries {
            let name = entry.name_str()?;
            let child_inode = self.read_inode(entry.entry.inode)?;

            // Use file_type_from_inode to get the correct file type including device files
            let file_type = self.file_type_from_inode(&child_inode, entry.entry.inode)?;

            result.push(DirectoryEntryInternal {
                name,
                file_type,
                file_id: entry.entry.inode as u64,
            });
        }

        Ok(result)
    }

    fn open(
        &self,
        node: &Arc<dyn VfsNode>,
        _flags: u32,
    ) -> Result<Arc<dyn FileObject>, FileSystemError> {
        #[cfg(test)]
        crate::println!("[ext2] open: Starting open operation");

        let file_type = node.file_type()?;

        #[cfg(test)]
        crate::println!("[ext2] open: File type = {:?}", file_type);

        match file_type {
            FileType::RegularFile => {
                #[cfg(test)]
                crate::println!("[ext2] open: Opening regular file");

                let ext2_node = node.as_any().downcast_ref::<Ext2Node>().ok_or_else(|| {
                    FileSystemError::new(
                        FileSystemErrorKind::InvalidOperation,
                        "Node is not an Ext2Node",
                    )
                })?;
                let inode_lock = self.get_inode_lock(ext2_node.inode_number());
                let _inode_guard = inode_lock.lock();
                let file_obj = Arc::new(Ext2FileObject::with_open_guard(
                    ext2_node.inode_number(),
                    ext2_node.id(),
                    self.pin_open_inode(ext2_node.inode_number()),
                ));

                // Set filesystem reference
                if let Some(fs_weak) = ext2_node.filesystem() {
                    file_obj.set_filesystem(fs_weak);
                }

                Ok(file_obj)
            }
            FileType::Directory => {
                #[cfg(test)]
                crate::println!("[ext2] open: Opening directory");

                let ext2_node = node.as_any().downcast_ref::<Ext2Node>().ok_or_else(|| {
                    FileSystemError::new(
                        FileSystemErrorKind::InvalidOperation,
                        "Node is not an Ext2Node",
                    )
                })?;
                let inode_lock = self.get_inode_lock(ext2_node.inode_number());
                let _inode_guard = inode_lock.lock();
                let dir_obj = Arc::new(Ext2DirectoryObject::with_open_guard(
                    ext2_node.inode_number(),
                    ext2_node.id(),
                    self.pin_open_inode(ext2_node.inode_number()),
                ));

                // Set filesystem reference
                if let Some(fs_weak) = ext2_node.filesystem() {
                    dir_obj.set_filesystem(fs_weak);
                }

                Ok(dir_obj)
            }
            FileType::CharDevice(device_info) => {
                #[cfg(test)]
                crate::println!(
                    "[ext2] Opening character device file: device_id={}",
                    device_info.device_id
                );

                let ext2_node = node.as_any().downcast_ref::<Ext2Node>().ok_or_else(|| {
                    FileSystemError::new(
                        FileSystemErrorKind::InvalidOperation,
                        "Node is not an Ext2Node",
                    )
                })?;
                let inode_lock = self.get_inode_lock(ext2_node.inode_number());
                let _inode_guard = inode_lock.lock();
                let char_device_obj = Arc::new(Ext2CharDeviceFileObject::with_open_guard(
                    device_info,
                    ext2_node.id(),
                    self.pin_open_inode(ext2_node.inode_number()),
                )?);

                // Set filesystem reference
                if let Some(fs_weak) = ext2_node.filesystem() {
                    char_device_obj.set_filesystem(fs_weak);
                }

                #[cfg(test)]
                crate::println!("[ext2] Character device file object created successfully");

                Ok(char_device_obj)
            }
            _ => {
                #[cfg(test)]
                crate::println!("[ext2] open: Unsupported file type: {:?}", file_type);

                Err(FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Unsupported file type for open operation",
                ))
            }
        }
    }

    fn create(
        &self,
        parent: &Arc<dyn VfsNode>,
        name: &String,
        file_type: FileType,
        mode: u32,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        let _change = crate::fs::vfs_v2::manager::NamespaceChange;
        self.create_labeled(
            parent,
            name,
            file_type,
            InodeAccess::for_creation(mode),
            None,
            None,
        )
    }
    fn create_labeled(
        &self,
        parent: &Arc<dyn VfsNode>,
        name: &String,
        file_type: FileType,
        access: InodeAccess,
        label: Option<&crate::shield::file::CreateContext>,
        acl: Option<&[u8]>,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        let _change = crate::fs::vfs_v2::manager::NamespaceChange;
        let ext2_parent = parent.as_any().downcast_ref::<Ext2Node>().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Invalid node type for ext2",
            )
        })?;

        // Check if it's a directory
        match ext2_parent.file_type() {
            Ok(FileType::Directory) => {}
            Ok(_) => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::NotADirectory,
                    "Parent is not a directory",
                ));
            }
            Err(e) => return Err(e),
        }

        // Acquire per-inode lock to serialize directory mutations on this parent
        let inode_lock = self.get_inode_lock(ext2_parent.inode_number());
        let _guard = inode_lock.lock();

        // Check if the entry already exists
        if self.check_entry_exists(ext2_parent.inode_number(), name)? {
            return Err(FileSystemError::new(
                FileSystemErrorKind::AlreadyExists,
                "File or directory already exists",
            ));
        }

        // Allocate an inode from the ext2 filesystem
        if self
            .read_inode(ext2_parent.inode_number())?
            .get_links_count()
            == 0
        {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotFound,
                "Parent directory was removed",
            ));
        }

        // Create the inode structure on disk
        let kind = match &file_type {
            FileType::RegularFile => EXT2_S_IFREG,
            FileType::Directory => EXT2_S_IFDIR,
            FileType::SymbolicLink(_) => EXT2_S_IFLNK,
            FileType::CharDevice(_) => EXT2_S_IFCHR,
            FileType::BlockDevice(_) => EXT2_S_IFBLK,
            FileType::Pipe => EXT2_S_IFIFO,
            FileType::Socket(_) => EXT2_S_IFSOCK,
            _ => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Unsupported file type for ext2",
                ));
            }
        } as u16;

        let new_inode_number = self.allocate_inode()?;
        let file_id = u64::from(new_inode_number);
        let mode = kind | (access.mode as u16 & 0o7777);
        // Create new inode with proper initialization
        let initial_nlinks: u16 = if file_type == FileType::Directory {
            2
        } else {
            1
        }; // Directory gets "." and initial link
        let timestamp = current_timestamp().unwrap_or(0).to_le();
        let mut new_inode = Ext2Inode {
            mode: mode.to_le(),
            uid: 0_u16.to_le(),
            size: 0_u32.to_le(),
            atime: timestamp,
            ctime: timestamp,
            mtime: timestamp,
            dtime: 0_u32.to_le(),
            gid: 0_u16.to_le(),
            links_count: initial_nlinks.to_le(),
            blocks: 0_u32.to_le(),
            flags: 0_u32.to_le(),
            osd1: 0_u32.to_le(),
            block: [0_u32; 15],
            generation: 0_u32.to_le(),
            file_acl: 0_u32.to_le(),
            dir_acl: 0_u32.to_le(),
            faddr: 0_u32.to_le(),
            osd2: [0u8; 12],
        };

        // Handle symbolic link target path storage
        if let FileType::SymbolicLink(target_path) = &file_type {
            let target_bytes = target_path.as_bytes();
            new_inode.size = (target_bytes.len() as u32).to_le();

            if target_bytes.len() < 60 {
                // Fast symlink: store target path directly in inode.block array
                // Clear the block array first
                new_inode.block = [0u32; 15];
                // Copy target path bytes into the block array safely
                // Convert to byte array representation and back to avoid alignment issues
                let mut block_as_bytes = [0u8; 60];
                block_as_bytes[..target_bytes.len()].copy_from_slice(target_bytes);

                // Copy the bytes to the block array as u32 values
                for (i, chunk) in block_as_bytes.chunks(4).enumerate() {
                    if i >= 15 {
                        break;
                    }
                    let mut val = [0u8; 4];
                    val[..chunk.len()].copy_from_slice(chunk);
                    new_inode.block[i] = u32::from_le_bytes(val);
                }
            } else {
                // Slow symlink: allocate a block and store target path there
                let block_number = self.allocate_block()? as u32;
                new_inode.block[0] = block_number.to_le();
                new_inode.blocks = (self.block_size / 512).to_le(); // Update block count

                // Write target path to the allocated block
                let mut block_data = vec![0u8; self.block_size as usize];
                block_data[..target_bytes.len()].copy_from_slice(target_bytes);

                let write_request = Box::new(crate::device::block::request::BlockIORequest {
                    request_type: crate::device::block::request::BlockIORequestType::Write,
                    sector: self.block_to_sector(block_number as u64),
                    sector_count: (self.block_size / 512) as usize,
                    head: 0,
                    cylinder: 0,
                    buffer: block_data,
                });

                let write_results = self.block_device.submit_requests(vec![write_request]);

                if let Some(write_result) = write_results.first() {
                    match &write_result.result {
                        Ok(_) => {}
                        Err(_) => {
                            return Err(FileSystemError::new(
                                FileSystemErrorKind::IoError,
                                "Failed to write symlink target data",
                            ));
                        }
                    }
                } else {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::IoError,
                        "No response from symlink target write",
                    ));
                }
            }
        }

        new_inode.set_native_owner(access.owner);
        // Handle device file information storage
        if let FileType::CharDevice(device_info) | FileType::BlockDevice(device_info) = &file_type {
            // Store device major/minor numbers in the first direct block pointer
            // This follows standard ext2 practice for device files
            // Extract major and minor from device_id (assuming device_id is major<<8 | minor)
            let major = (device_info.device_id >> 8) & 0xFF;
            let minor = device_info.device_id & 0xFF;
            let device_id = (major << 8) | minor;
            new_inode.block[0] = (device_id as u32).to_le();
            new_inode.size = 0_u32.to_le(); // Device files have no size
        }

        // Initialize directory contents BEFORE writing inode to avoid race condition
        // This ensures the inode is written with the correct block pointer from the start
        if matches!(file_type, FileType::Directory) {
            // Allocate a block for the directory
            let block_number = self.allocate_block()?;
            // crate::println!(
            //     "[ext2] create: allocated block {} for new dir inode {}",
            //     block_number,
            //     new_inode_number
            // );

            // Create directory entries for . and ..
            let block_size = self.block_size as usize;
            let mut block_data = vec![0u8; block_size];

            // Create "." entry
            let dot_entry_size = 12;
            let dot_inode = new_inode_number.to_le_bytes();
            let dot_rec_len = dot_entry_size as u16;
            let dot_name_len = 1u8;
            let dot_file_type = 2u8; // Directory

            block_data[0..4].copy_from_slice(&dot_inode);
            block_data[4..6].copy_from_slice(&dot_rec_len.to_le_bytes());
            block_data[6] = dot_name_len;
            block_data[7] = dot_file_type;
            block_data[8] = b'.';

            // Create ".." entry - takes up the rest of block
            let dotdot_offset = dot_entry_size;
            let dotdot_rec_len = (block_size - dotdot_offset) as u16;
            let dotdot_name_len = 2u8;
            let dotdot_file_type = 2u8; // Directory
            let dotdot_inode = ext2_parent.inode_number().to_le_bytes();

            block_data[dotdot_offset..dotdot_offset + 4].copy_from_slice(&dotdot_inode);
            block_data[dotdot_offset + 4..dotdot_offset + 6]
                .copy_from_slice(&dotdot_rec_len.to_le_bytes());
            block_data[dotdot_offset + 6] = dotdot_name_len;
            block_data[dotdot_offset + 7] = dotdot_file_type;
            block_data[dotdot_offset + 8] = b'.';
            block_data[dotdot_offset + 9] = b'.';

            // Write block to disk
            self.write_block_cached(block_number as u64, &block_data)?;

            // Set block pointer and size in new_inode BEFORE writing
            new_inode.block[0] = block_number as u32;
            new_inode.size = block_size as u32;
            new_inode.blocks = (self.block_size / 512).to_le();
        }

        // Write the inode to disk (now with correct block pointer if directory)
        self.write_new_inode(new_inode_number, &new_inode)?;

        // Add directory entry to parent directory
        // Create new node
        let new_node = match &file_type {
            FileType::RegularFile => Arc::new(Ext2Node::new(
                new_inode_number,
                FileType::RegularFile,
                file_id,
            )),
            FileType::Directory => Arc::new(Ext2Node::new(
                new_inode_number,
                FileType::Directory,
                file_id,
            )),
            FileType::SymbolicLink(_) => {
                Arc::new(Ext2Node::new(new_inode_number, file_type.clone(), file_id))
            }
            FileType::CharDevice(_) => {
                Arc::new(Ext2Node::new(new_inode_number, file_type.clone(), file_id))
            }
            FileType::BlockDevice(_) => {
                Arc::new(Ext2Node::new(new_inode_number, file_type.clone(), file_id))
            }
            FileType::Pipe => Arc::new(Ext2Node::new(new_inode_number, FileType::Pipe, file_id)),
            FileType::Socket(_) => {
                Arc::new(Ext2Node::new(new_inode_number, file_type.clone(), file_id))
            }
            _ => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Unsupported file type for ext2",
                ));
            }
        };

        // Set filesystem reference
        if let Some(fs_ref) = ext2_parent.filesystem() {
            new_node.set_filesystem(fs_ref);
        }

        if let Some(acl) = acl {
            if let Err(error) = self.store_ext2_xattr(
                new_inode_number,
                scarlet_abi::shield::FILE_ACCESS_ACL,
                acl,
                crate::fs::vfs_v2::xattr::SetMode::Create,
                true,
            ) {
                drop(new_node);
                self.discard_created_inode(new_inode_number)?;
                return Err(FileSystemError::new(
                    FileSystemErrorKind::IoError,
                    format!("Cannot initialize inode ACL: {error:?}"),
                ));
            }
        }
        if let Some(label) = label {
            if let Err(reason) = label.initialize(new_node.as_ref()) {
                drop(new_node);
                self.discard_created_inode(new_inode_number).map_err(|cleanup| {
                    FileSystemError::new(
                        cleanup.kind,
                        format!(
                            "Label initialization failed ({}); failed to release created inode {}: {}",
                            reason, new_inode_number, cleanup.message
                        ),
                    )
                })?;
                return Err(FileSystemError::new(
                    FileSystemErrorKind::PermissionDenied,
                    reason,
                ));
            }
        }
        self.add_directory_entry(
            ext2_parent.inode_number(),
            name,
            new_inode_number,
            file_type.clone(),
        )?;

        if matches!(file_type, FileType::Directory) {
            // Update parent directory's nlinks count (removing ".." entry)
            let mut parent_inode = self.read_inode(ext2_parent.inode_number())?;
            parent_inode.links_count = (u16::from_le(parent_inode.links_count) + 1).to_le();
            self.write_inode(ext2_parent.inode_number(), &parent_inode)?;

            // The new inode can live in a different group from its parent.
            self.with_allocation_lock(|| {
                let group = (new_inode_number - 1) / self.superblock.get_inodes_per_group();
                let mut bgd = self.read_group_descriptor(group)?;
                bgd.used_dirs_count = u16::from_le(bgd.used_dirs_count).saturating_add(1).to_le();
                self.update_group_descriptor(group, &bgd)
            })?;
        }

        Ok(new_node)
    }

    fn remove(&self, parent: &Arc<dyn VfsNode>, name: &String) -> Result<(), FileSystemError> {
        let _change = crate::fs::vfs_v2::manager::NamespaceChange;
        // Prevent deletion of special entries
        if name == "." || name == ".." {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidOperation,
                "Cannot delete '.' or '..' entries",
            ));
        }

        let ext2_parent = parent.as_any().downcast_ref::<Ext2Node>().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Invalid node type for ext2",
            )
        })?;

        // Check if it's a directory
        match ext2_parent.file_type() {
            Ok(FileType::Directory) => {}
            Ok(_) => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::NotADirectory,
                    "Parent is not a directory",
                ));
            }
            Err(e) => return Err(e),
        }

        // Acquire per-inode lock to serialize directory mutations on this parent
        let inode_lock = self.get_inode_lock(ext2_parent.inode_number());
        let _guard = inode_lock.lock();

        // Try to lookup the file to ensure it exists and get its inode number
        let node = self.lookup_locked(ext2_parent, name)?;
        let ext2_node = node.as_any().downcast_ref::<Ext2Node>().ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Invalid node type for ext2",
            )
        })?;

        let inode_number = ext2_node.inode_number();
        if inode_number == ext2_parent.inode_number() || inode_number == self.root_inode {
            return Err(FileSystemError::new(
                FileSystemErrorKind::Busy,
                "Cannot remove ext2 root/self",
            ));
        }
        let target_lock = self.get_inode_lock(inode_number);
        let _target_guard = target_lock.lock();
        let mut inode = self.read_inode(inode_number)?;
        let is_directory = inode.is_dir();
        if is_directory
            && self
                .readdir(&node)?
                .iter()
                .any(|entry| entry.name != "." && entry.name != "..")
        {
            return Err(FileSystemError::new(
                FileSystemErrorKind::DirectoryNotEmpty,
                "Directory not empty",
            ));
        }
        let links = inode.get_links_count();
        let reclaim = is_directory || links <= 1;

        // Remove the directory entry from the parent directory
        self.remove_directory_entry(ext2_parent.inode_number(), name)?;

        if !reclaim {
            // Other hard links still own the inode and its cached contents.
            inode.links_count = (links - 1).to_le();
            self.write_inode(inode_number, &inode)?;
            return Ok(());
        }
        if is_directory {
            let mut parent_inode = self.read_inode(ext2_parent.inode_number())?;
            parent_inode.links_count = parent_inode.get_links_count().saturating_sub(1).to_le();
            self.write_inode(ext2_parent.inode_number(), &parent_inode)?;
        }
        // Publish a detached inode without freeing its data. Existing fds,
        // mappings and cwd nodes keep their guards; a later allocation reaps it
        // once all references have disappeared. Drop itself does no disk I/O.
        inode.links_count = 0;
        self.write_inode(inode_number, &inode)?;
        self.unlinked_inodes.lock().insert(inode_number, ());
        Ok(())
    }

    fn create_hardlink(
        &self,
        link_parent: &Arc<dyn VfsNode>,
        link_name: &String,
        target_node: &Arc<dyn VfsNode>,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        let _change = crate::fs::vfs_v2::manager::NamespaceChange;
        let parent = link_parent
            .as_any()
            .downcast_ref::<Ext2Node>()
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::CrossDevice, "Not an ext2 parent")
            })?;
        let target = target_node
            .as_any()
            .downcast_ref::<Ext2Node>()
            .ok_or_else(|| {
                FileSystemError::new(FileSystemErrorKind::CrossDevice, "Not an ext2 target")
            })?;
        if !parent.is_directory()? {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotADirectory,
                "Link parent is not a directory",
            ));
        }
        if target.is_directory()? {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidOperation,
                "Cannot hard link a directory",
            ));
        }
        if link_name.is_empty() || link_name.len() > 255 || link_name.contains('/') {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidPath,
                "Invalid hard link name",
            ));
        }
        for node in [parent, target] {
            if node
                .filesystem()
                .and_then(|fs| fs.upgrade())
                .is_none_or(|fs| fs.fs_id() != self.fs_id())
            {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::CrossDevice,
                    "Hard links require one filesystem",
                ));
            }
        }
        let parent_lock = self.get_inode_lock(parent.inode_number());
        let _parent_guard = parent_lock.lock();
        let target_lock = self.get_inode_lock(target.inode_number());
        let _target_guard = target_lock.lock();
        if self.read_inode(parent.inode_number())?.get_links_count() == 0 {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotFound,
                "Link parent was removed",
            ));
        }
        match self.lookup_locked(parent, link_name) {
            Ok(_) => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::FileExists,
                    "Link already exists",
                ));
            }
            Err(error) if error.kind == FileSystemErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut inode = self.read_inode(target.inode_number())?;
        let old_links = inode.get_links_count();
        if old_links == 0 {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotFound,
                "Link target was removed",
            ));
        }
        let links = old_links.checked_add(1).ok_or_else(|| {
            FileSystemError::new(
                FileSystemErrorKind::ValueOverflow,
                "Too many ext2 hard links",
            )
        })?;
        inode.links_count = links.to_le();
        self.write_inode(target.inode_number(), &inode)?;
        if let Err(error) = self.add_directory_entry(
            parent.inode_number(),
            link_name,
            target.inode_number(),
            target.file_type()?,
        ) {
            inode.links_count = old_links.to_le();
            self.write_inode(target.inode_number(), &inode)?;
            return Err(error);
        }
        Ok(target_node.clone())
    }

    fn rename(
        &self,
        old_parent: &Arc<dyn VfsNode>,
        old_name: &String,
        new_parent: &Arc<dyn VfsNode>,
        new_name: &String,
    ) -> Result<(), FileSystemError> {
        let _change = crate::fs::vfs_v2::manager::NamespaceChange;
        let ext2_old_parent = old_parent
            .as_any()
            .downcast_ref::<Ext2Node>()
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Invalid old parent node type for ext2",
                )
            })?;

        let ext2_new_parent = new_parent
            .as_any()
            .downcast_ref::<Ext2Node>()
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Invalid new parent node type for ext2",
                )
            })?;

        // Both parents must be directories
        match ext2_old_parent.file_type() {
            Ok(FileType::Directory) => {}
            Ok(_) => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::NotADirectory,
                    "Source parent is not a directory",
                ));
            }
            Err(e) => return Err(e),
        }
        match ext2_new_parent.file_type() {
            Ok(FileType::Directory) => {}
            Ok(_) => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::NotADirectory,
                    "Destination parent is not a directory",
                ));
            }
            Err(e) => return Err(e),
        }

        let old_parent_ino = ext2_old_parent.inode_number();
        let new_parent_ino = ext2_new_parent.inode_number();
        let same_parent = old_parent_ino == new_parent_ino;

        // No-op when both parent and name are identical
        if same_parent && old_name == new_name {
            return Ok(());
        }

        // Look up the source entry
        let src_node = self.lookup(old_parent, old_name)?;
        let src_ext2 = src_node
            .as_any()
            .downcast_ref::<Ext2Node>()
            .ok_or_else(|| {
                FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "Source node is not an Ext2Node",
                )
            })?;
        let src_inode_num = src_ext2.inode_number();
        let src_file_type = src_ext2.file_type()?;
        let src_is_dir = src_file_type == FileType::Directory;

        // Validate against an existing destination entry (if present)
        if let Ok(dst_node) = self.lookup(new_parent, new_name) {
            let dst_ext2 = dst_node
                .as_any()
                .downcast_ref::<Ext2Node>()
                .ok_or_else(|| {
                    FileSystemError::new(
                        FileSystemErrorKind::NotSupported,
                        "Destination node is not an Ext2Node",
                    )
                })?;
            let dst_is_dir = dst_ext2.file_type()? == FileType::Directory;
            // Renaming one hardlink onto another name of the same inode is a
            // no-op. Removing either entry here would change its link count.
            if dst_ext2.inode_number() == src_inode_num {
                return Ok(());
            }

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
                // Destination directory must be empty
                let dst_entries =
                    self.read_directory_entries(&self.read_inode(dst_ext2.inode_number())?)?;
                let non_dot = dst_entries
                    .iter()
                    .filter(|e| e.name_str().map(|n| n != "." && n != "..").unwrap_or(false))
                    .count();
                if non_dot > 0 {
                    return Err(FileSystemError::new(
                        FileSystemErrorKind::DirectoryNotEmpty,
                        "Destination directory is not empty",
                    ));
                }
                // Remove the destination entry first
                self.remove(new_parent, new_name)?;
            } else {
                // Remove the destination file entry
                self.remove(new_parent, new_name)?;
            }
        }

        // VFS still serializes rename validation with other namespace changes.
        // Directory readers now use these per-inode locks independently: keep
        // both parents stable while publishing the move, in inode order.
        let first_parent = self.get_inode_lock(old_parent_ino.min(new_parent_ino));
        let second_parent =
            (!same_parent).then(|| self.get_inode_lock(old_parent_ino.max(new_parent_ino)));
        let _first_guard = first_parent.lock();
        let _second_guard = second_parent.as_ref().map(|lock| lock.lock());

        let source_lock = (src_is_dir && !same_parent).then(|| self.get_inode_lock(src_inode_num));
        let _source_guard = source_lock.as_ref().map(|lock| lock.lock());
        let parent_update = if src_is_dir && !same_parent {
            Some(self.directory_parent_update(src_inode_num, old_parent_ino, new_parent_ino)?)
        } else {
            None
        };

        // Add new directory entry in new_parent pointing to the source inode
        self.add_directory_entry(new_parent_ino, new_name, src_inode_num, src_file_type)?;

        // Remove old directory entry from old_parent (without freeing the inode)
        self.remove_directory_entry(old_parent_ino, old_name)?;

        // The moved directory's '..' and both link counts must describe the
        // same parent. Updating counts alone leaves a stale on-disk back-reference.
        if let Some((block, data)) = parent_update {
            self.write_block_cached(block, &data)?;
            // Decrement old_parent link count (losing one ".." back-reference)
            let mut old_parent_inode = self.read_inode(old_parent_ino)?;
            let links = u16::from_le(old_parent_inode.links_count);
            if links > 0 {
                old_parent_inode.links_count = (links - 1).to_le();
                self.write_inode(old_parent_ino, &old_parent_inode)?;
            }

            // Increment new_parent link count (gaining one ".." back-reference)
            let mut new_parent_inode = self.read_inode(new_parent_ino)?;
            let links = u16::from_le(new_parent_inode.links_count);
            new_parent_inode.links_count = (links + 1).to_le();
            self.write_inode(new_parent_ino, &new_parent_inode)?;
        }

        Ok(())
    }

    fn root_node(&self) -> Arc<dyn VfsNode> {
        self.root.read().clone()
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Register the ext2 driver with the filesystem driver manager
fn register_driver() {
    let manager = get_fs_driver_manager();
    manager.register_driver(Box::new(Ext2Driver));
}

driver_initcall!(register_driver);
