//! ext2 data structures
//!
//! This module defines the on-disk data structures used by the ext2 filesystem.
//! All structures are packed and follow the ext2 filesystem specification.

use crate::fs::{FileSystemError, FileSystemErrorKind};
use alloc::{boxed::Box, format, string::String, vec};
use core::mem;

/// ext2 magic number
pub const EXT2_SUPER_MAGIC: u16 = 0xEF53;

/// The compatible feature bit indicating that external EA blocks are in use.
pub const EXT2_FEATURE_COMPAT_EXT_ATTR: u32 = 0x0008;

/// The read-only-compatible feature bit required once a regular file's size
/// no longer fits in a signed 32-bit integer.
pub const EXT2_FEATURE_RO_COMPAT_LARGE_FILE: u32 = 0x0002;
/// Largest regular file that does not need the `large_file` feature.
pub const EXT2_MAX_NON_LARGE_SIZE: u64 = i32::MAX as u64;

/// ext2 extended-attribute block magic (`0xEA020000` on disk).
pub const EXT2_XATTR_MAGIC: u32 = 0xEA02_0000;
pub const EXT2_XATTR_REFCOUNT_MAX: u32 = 1024;
pub const EXT2_XATTR_HEADER_SIZE: usize = 32;
pub const EXT2_XATTR_ENTRY_SIZE: usize = 16;
pub const EXT2_XATTR_PAD: usize = 4;
/// Prefix of an inode-body extended-attribute area. Unlike an external EA
/// block, this consists only of the magic value followed by entries.
pub const EXT2_XATTR_IBODY_HEADER_SIZE: usize = 4;
/// Inodes can carry `i_extra_isize` and inode-body EAs after the original
/// 128-byte ext2 inode. The extension is aligned to four bytes.
pub const EXT2_GOOD_OLD_INODE_SIZE: usize = 128;
pub const EXT2_INODE_EXTRA_ISIZE_OFFSET: usize = EXT2_GOOD_OLD_INODE_SIZE;
pub const EXT2_MINIMAL_EXTRA_ISIZE: usize = 4;

/// Extended-attribute name indexes. Index zero stores the VFS name verbatim.
pub const EXT2_XATTR_INDEX_USER: u8 = 1;
pub const EXT2_XATTR_INDEX_POSIX_ACL_ACCESS: u8 = 2;
pub const EXT2_XATTR_INDEX_POSIX_ACL_DEFAULT: u8 = 3;
pub const EXT2_XATTR_INDEX_TRUSTED: u8 = 4;
// e2fsprogs' system.* namespace uses index 7; index 5 is reserved for Lustre.
pub const EXT2_XATTR_INDEX_SYSTEM: u8 = 7;
pub const EXT2_XATTR_INDEX_SECURITY: u8 = 6;

/// ext2 root inode number
pub const EXT2_ROOT_INO: u32 = 2;

/// ext2 file type constants for inode mode field
pub const EXT2_S_IFMT: u16 = 0xF000; // File type mask
pub const EXT2_S_IFREG: u16 = 0x8000; // Regular file
pub const EXT2_S_IFDIR: u16 = 0x4000; // Directory
pub const EXT2_S_IFLNK: u16 = 0xA000; // Symbolic link
pub const EXT2_S_IFCHR: u16 = 0x2000; // Character device
pub const EXT2_S_IFBLK: u16 = 0x6000; // Block device
pub const EXT2_S_IFIFO: u16 = 0x1000; // FIFO (pipe)
pub const EXT2_S_IFSOCK: u16 = 0xC000; // Socket

/// Header of one external ext2 extended-attribute block.
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct Ext2XattrHeader {
    pub magic: u32,
    pub refcount: u32,
    pub blocks: u32,
    pub hash: u32,
    pub reserved: [u32; 4],
}

impl Ext2XattrHeader {
    pub fn from_bytes(data: &[u8]) -> Result<Self, FileSystemError> {
        if data.len() < EXT2_XATTR_HEADER_SIZE {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Insufficient data for ext2 xattr header",
            ));
        }
        Ok(unsafe { *(data.as_ptr() as *const Self) })
    }

    pub fn refcount(&self) -> u32 {
        u32::from_le(self.refcount)
    }
}

/// Fixed header of an external ext2 extended-attribute entry.
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct Ext2XattrEntry {
    pub name_len: u8,
    pub name_index: u8,
    pub value_offs: u16,
    pub value_block: u32,
    pub value_size: u32,
    pub hash: u32,
}

impl Ext2XattrEntry {
    pub fn from_bytes(data: &[u8]) -> Result<Self, FileSystemError> {
        if data.len() < EXT2_XATTR_ENTRY_SIZE {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Insufficient data for ext2 xattr entry",
            ));
        }
        Ok(unsafe { *(data.as_ptr() as *const Self) })
    }
}

/// Entry alignment is `align(EXT2_XATTR_ENTRY_SIZE + name_len, 4)`.
pub fn ext2_xattr_entry_len(name_len: usize) -> Option<usize> {
    EXT2_XATTR_ENTRY_SIZE
        .checked_add(name_len)
        .and_then(|len| len.checked_add(EXT2_XATTR_PAD - 1))
        .map(|len| len & !(EXT2_XATTR_PAD - 1))
}

/// Value alignment is the on-disk `EXT2_XATTR_SIZE` macro.
pub fn ext2_xattr_value_len(value_len: usize) -> Option<usize> {
    value_len
        .checked_add(EXT2_XATTR_PAD - 1)
        .map(|len| len & !(EXT2_XATTR_PAD - 1))
}

/// ext2 Superblock structure
///
/// This structure represents the superblock of an ext2 filesystem.
/// It contains essential information about the filesystem layout and parameters.
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct Ext2Superblock {
    /// Total number of inodes
    pub inodes_count: u32,
    /// Total number of blocks
    pub blocks_count: u32,
    /// Number of blocks reserved for superuser
    pub r_blocks_count: u32,
    /// Number of free blocks
    pub free_blocks_count: u32,
    /// Number of free inodes
    pub free_inodes_count: u32,
    /// First data block (0 for 1K blocks, 1 for larger blocks)
    pub first_data_block: u32,
    /// Block size (log2(block_size) - 10)
    pub log_block_size: u32,
    /// Fragment size (log2(fragment_size) - 10)
    pub log_frag_size: u32,
    /// Number of blocks per group
    pub blocks_per_group: u32,
    /// Number of fragments per group
    pub frags_per_group: u32,
    /// Number of inodes per group
    pub inodes_per_group: u32,
    /// Mount time
    pub mtime: u32,
    /// Write time
    pub wtime: u32,
    /// Mount count
    pub mnt_count: u16,
    /// Maximum mount count
    pub max_mnt_count: u16,
    /// Magic signature
    pub magic: u16,
    /// File system state
    pub state: u16,
    /// Behavior when detecting errors
    pub errors: u16,
    /// Minor revision level
    pub minor_rev_level: u16,
    /// Time of last check
    pub lastcheck: u32,
    /// Maximum time between checks
    pub checkinterval: u32,
    /// Creator OS
    pub creator_os: u32,
    /// Revision level
    pub rev_level: u32,
    /// Default uid for reserved blocks
    pub def_resuid: u16,
    /// Default gid for reserved blocks
    pub def_resgid: u16,
    /// First non-reserved inode
    pub first_ino: u32,
    /// Size of inode structure
    pub inode_size: u16,
    /// Block group this superblock is part of
    pub block_group_nr: u16,
    /// Compatible feature set
    pub feature_compat: u32,
    /// Incompatible feature set
    pub feature_incompat: u32,
    /// Read-only feature set
    pub feature_ro_compat: u32,
    /// 128-bit UUID for volume
    pub uuid: [u8; 16],
    /// Volume name
    pub volume_name: [u8; 16],
    /// Directory where last mounted
    pub last_mounted: [u8; 64],
    /// Algorithm usage bitmap
    pub algorithm_usage_bitmap: u32,
    /// Number of blocks to try to preallocate for files
    pub prealloc_blocks: u8,
    /// Number of blocks to preallocate for directories
    pub prealloc_dir_blocks: u8,
    /// Padding to 1024 bytes
    pub padding: [u8; 1024 - 204],
}

impl Ext2Superblock {
    /// Parse superblock from raw bytes using unsafe type conversion for efficiency
    pub fn from_bytes(data: &[u8]) -> Result<Self, FileSystemError> {
        // Standard ext2 superblock is 1024 bytes, but our struct might be slightly larger due to alignment
        if data.len() < 1024 {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                format!(
                    "Insufficient data for ext2 superblock: got {} bytes, need at least 1024 bytes",
                    data.len()
                ),
            ));
        }

        // Use unsafe cast for efficiency since ext2 structures are packed and have fixed layout
        let superblock = unsafe {
            // Ensure proper alignment by copying to stack
            let mut aligned_data = [0u8; 1024];
            aligned_data[..1024].copy_from_slice(&data[..1024]);
            *(aligned_data.as_ptr() as *const Self)
        };

        // Validate magic number to ensure we have a valid ext2 superblock
        if u16::from_le(superblock.magic) != EXT2_SUPER_MAGIC {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Invalid ext2 magic number",
            ));
        }

        Ok(superblock)
    }

    /// Parse superblock from raw bytes and return as Box to avoid stack overflow
    pub fn from_bytes_boxed(data: &[u8]) -> Result<Box<Self>, FileSystemError> {
        // Standard ext2 superblock is 1024 bytes, but our struct might be slightly larger due to alignment
        if data.len() < 1024 {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                format!(
                    "Insufficient data for ext2 superblock: got {} bytes, need at least 1024 bytes",
                    data.len()
                ),
            ));
        }

        // Safe approach: create zeroed superblock on heap, then copy data
        let mut superblock = Box::new(unsafe { core::mem::zeroed::<Self>() });

        // Copy data safely
        unsafe {
            core::ptr::copy_nonoverlapping(
                data.as_ptr(),
                superblock.as_mut() as *mut Self as *mut u8,
                core::mem::size_of::<Self>().min(1024),
            );
        }

        // Validate magic number to ensure we have a valid ext2 superblock
        if u16::from_le(superblock.magic) != EXT2_SUPER_MAGIC {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Invalid ext2 magic number",
            ));
        }

        Ok(superblock)
    }

    /// Get block size in bytes
    pub fn get_block_size(&self) -> u32 {
        1024 << u32::from_le(self.log_block_size)
    }

    /// Get total blocks count
    pub fn get_blocks_count(&self) -> u32 {
        u32::from_le(self.blocks_count)
    }

    /// Get total inodes count  
    pub fn get_inodes_count(&self) -> u32 {
        u32::from_le(self.inodes_count)
    }

    /// Get blocks per group
    pub fn get_blocks_per_group(&self) -> u32 {
        u32::from_le(self.blocks_per_group)
    }

    /// Get inodes per group
    pub fn get_inodes_per_group(&self) -> u32 {
        u32::from_le(self.inodes_per_group)
    }

    /// Get inode size
    pub fn get_inode_size(&self) -> u16 {
        u16::from_le(self.inode_size)
    }

    /// Get first data block
    pub fn get_first_data_block(&self) -> u32 {
        u32::from_le(self.first_data_block)
    }
}

/// ext2 Block Group Descriptor
///
/// Each block group has a descriptor that contains information about
/// the location of important data structures within that group.
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct Ext2BlockGroupDescriptor {
    /// Block address of block bitmap
    pub block_bitmap: u32,
    /// Block address of inode bitmap
    pub inode_bitmap: u32,
    /// Block address of inode table
    pub inode_table: u32,
    /// Number of free blocks in group
    pub free_blocks_count: u16,
    /// Number of free inodes in group
    pub free_inodes_count: u16,
    /// Number of directories in group
    pub used_dirs_count: u16,
    /// Padding to 32 bytes
    pub pad: u16,
    /// Reserved for future use
    pub reserved: [u32; 3],
}

impl Ext2BlockGroupDescriptor {
    /// Parse block group descriptor from raw bytes using unsafe type conversion
    pub fn from_bytes(data: &[u8]) -> Result<Self, FileSystemError> {
        if data.len() < mem::size_of::<Self>() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Insufficient data for ext2 block group descriptor",
            ));
        }

        // Use unsafe cast for efficiency since the structure is packed and has fixed layout
        let descriptor = unsafe { *(data.as_ptr() as *const Self) };

        Ok(descriptor)
    }

    /// Get block bitmap address
    pub fn get_block_bitmap(&self) -> u32 {
        u32::from_le(self.block_bitmap)
    }

    /// Get inode bitmap address
    pub fn get_inode_bitmap(&self) -> u32 {
        u32::from_le(self.inode_bitmap)
    }

    /// Get inode table address
    pub fn get_inode_table(&self) -> u32 {
        u32::from_le(self.inode_table)
    }

    /// Get free blocks count
    pub fn get_free_blocks_count(&self) -> u16 {
        u16::from_le(self.free_blocks_count)
    }

    /// Set free blocks count
    pub fn set_free_blocks_count(&mut self, count: u16) {
        self.free_blocks_count = count.to_le();
    }

    /// Get free inodes count
    pub fn get_free_inodes_count(&self) -> u16 {
        u16::from_le(self.free_inodes_count)
    }

    /// Set free inodes count
    pub fn set_free_inodes_count(&mut self, count: u16) {
        self.free_inodes_count = count.to_le();
    }

    /// Get used directories count
    pub fn get_used_dirs_count(&self) -> u16 {
        u16::from_le(self.used_dirs_count)
    }

    /// Set used directories count
    pub fn set_used_dirs_count(&mut self, count: u16) {
        self.used_dirs_count = count.to_le();
    }

    /// Write the descriptor back to bytes
    pub fn write_to_bytes(&self, data: &mut [u8]) {
        if data.len() >= mem::size_of::<Self>() {
            unsafe {
                let ptr = data.as_mut_ptr() as *mut Self;
                *ptr = *self;
            }
        }
    }
}

/// ext2 Inode structure
///
/// Each file and directory is represented by an inode that contains
/// metadata about the file and pointers to its data blocks.
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct Ext2Inode {
    /// File mode (permissions and file type)
    pub mode: u16,
    /// Owner UID
    pub uid: u16,
    /// Low 32 bits of the size in bytes; use `get_size`/`set_size`
    pub size: u32,
    /// Access time
    pub atime: u32,
    /// Inode status-change time (not a file birth timestamp)
    pub ctime: u32,
    /// Modification time
    pub mtime: u32,
    /// Deletion time
    pub dtime: u32,
    /// Group ID
    pub gid: u16,
    /// Link count
    pub links_count: u16,
    /// Blocks count (512-byte blocks)
    pub blocks: u32,
    /// File flags
    pub flags: u32,
    /// OS dependent 1
    pub osd1: u32,
    /// Pointers to blocks (0-11 direct, 12 indirect, 13 double indirect, 14 triple indirect)
    pub block: [u32; 15],
    /// File version (for NFS)
    pub generation: u32,
    /// File ACL
    pub file_acl: u32,
    /// High 32 bits of a regular file's size; directory ACL otherwise
    pub dir_acl: u32,
    /// Fragment address
    pub faddr: u32,
    /// OS dependent 2
    pub osd2: [u8; 12],
}

impl Ext2Inode {
    /// Linux-format osd2 uid/gid high words occupy offsets four and six.
    /// https://www.kernel.org/doc/html/latest/filesystems/ext4/inodes.html
    pub fn native_owner(&self) -> crate::shield::identity::ActiveIdentity {
        crate::shield::identity::ActiveIdentity {
            principal: crate::shield::identity::Principal(
                u32::from(u16::from_le(self.uid))
                    | (u32::from(u16::from_le_bytes(self.osd2[4..6].try_into().unwrap())) << 16),
            ),
            group: crate::shield::identity::Group(
                u32::from(u16::from_le(self.gid))
                    | (u32::from(u16::from_le_bytes(self.osd2[6..8].try_into().unwrap())) << 16),
            ),
        }
    }
    pub fn set_native_owner(&mut self, owner: crate::shield::identity::ActiveIdentity) {
        self.uid = (owner.principal.0 as u16).to_le();
        self.gid = (owner.group.0 as u16).to_le();
        self.osd2[4..6].copy_from_slice(&((owner.principal.0 >> 16) as u16).to_le_bytes());
        self.osd2[6..8].copy_from_slice(&((owner.group.0 >> 16) as u16).to_le_bytes());
    }
    pub fn empty() -> Self {
        Self {
            mode: 0,
            uid: 0,
            size: 0,
            atime: 0,
            ctime: 0,
            mtime: 0,
            dtime: 0,
            gid: 0,
            links_count: 0,
            blocks: 0,
            flags: 0,
            osd1: 0,
            block: [0; 15],
            generation: 0,
            file_acl: 0,
            dir_acl: 0,
            faddr: 0,
            osd2: [0; 12],
        }
    }
    /// Parse inode from raw bytes using unsafe type conversion for efficiency
    pub fn from_bytes(data: &[u8]) -> Result<Self, FileSystemError> {
        if data.len() < mem::size_of::<Self>() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Insufficient data for ext2 inode",
            ));
        }

        // Use unsafe cast for efficiency since the inode structure is packed and has fixed layout
        let inode = unsafe { *(data.as_ptr() as *const Self) };

        Ok(inode)
    }

    /// Get file mode (permissions and type)
    pub fn get_mode(&self) -> u16 {
        u16::from_le(self.mode)
    }

    /// Get file size in bytes. Only regular files keep the upper half in
    /// `dir_acl`. Like Linux and e2fsprogs, read it without consulting the
    /// `large_file` feature: the field is zero whenever the size fits 32 bits.
    pub fn get_size(&self) -> u64 {
        let low = u64::from(u32::from_le(self.size));
        if self.is_file() {
            low | (u64::from(u32::from_le(self.dir_acl)) << 32)
        } else {
            low
        }
    }

    /// File size as an in-memory length. Fails instead of truncating when a
    /// 32-bit kernel meets a file it cannot address.
    pub fn get_size_in_memory(&self) -> Result<usize, FileSystemError> {
        usize::try_from(self.get_size()).map_err(|_| {
            FileSystemError::new(
                FileSystemErrorKind::ValueOverflow,
                "ext2 file size exceeds the address size",
            )
        })
    }

    /// Set both halves of the file size. The caller enables the `large_file`
    /// feature before writing an inode larger than `EXT2_MAX_NON_LARGE_SIZE`.
    pub fn set_size(&mut self, size: u64) -> Result<(), FileSystemError> {
        if self.is_file() {
            self.dir_acl = ((size >> 32) as u32).to_le();
        } else if size > u64::from(u32::MAX) {
            return Err(FileSystemError::new(
                FileSystemErrorKind::ValueOverflow,
                "ext2 size of a non-regular file exceeds 32 bits",
            ));
        }
        self.size = (size as u32).to_le();
        Ok(())
    }

    /// Get modification time
    pub fn get_mtime(&self) -> u32 {
        u32::from_le(self.mtime)
    }

    /// Get access time
    pub fn get_atime(&self) -> u32 {
        u32::from_le(self.atime)
    }

    /// Get inode status-change time
    pub fn get_ctime(&self) -> u32 {
        u32::from_le(self.ctime)
    }

    /// Get link count
    pub fn get_links_count(&self) -> u16 {
        u16::from_le(self.links_count)
    }

    /// Get blocks count (512-byte blocks)
    pub fn get_blocks(&self) -> u32 {
        u32::from_le(self.blocks)
    }

    /// External extended-attribute block, or zero when none is attached.
    pub fn get_file_acl(&self) -> u32 {
        u32::from_le(self.file_acl)
    }

    pub fn set_file_acl(&mut self, block: u32) {
        self.file_acl = block.to_le();
    }

    /// Get block pointer at index
    pub fn get_block(&self, index: usize) -> Option<u32> {
        if index < 15 {
            Some(u32::from_le(self.block[index]))
        } else {
            None
        }
    }

    /// Check if this is a directory
    pub fn is_dir(&self) -> bool {
        (self.get_mode() & EXT2_S_IFMT) == EXT2_S_IFDIR
    }

    /// Check if this is a regular file
    pub fn is_file(&self) -> bool {
        (self.get_mode() & EXT2_S_IFMT) == EXT2_S_IFREG
    }

    /// Check if this is a character device
    pub fn is_char_device(&self) -> bool {
        (self.get_mode() & EXT2_S_IFMT) == EXT2_S_IFCHR
    }

    /// Check if this is a block device
    pub fn is_block_device(&self) -> bool {
        (self.get_mode() & EXT2_S_IFMT) == EXT2_S_IFBLK
    }

    /// Check if this is a symbolic link
    pub fn is_symlink(&self) -> bool {
        (self.get_mode() & EXT2_S_IFMT) == EXT2_S_IFLNK
    }

    /// Inline symlinks have no data blocks. Size alone is insufficient:
    /// e2fsprogs stores a 60-byte target in a block, while older Scarlet
    /// images can contain an inline target of that size. An external xattr
    /// block contributes to i_blocks but does not hold the link target.
    pub fn is_fast_symlink(&self, block_size: u32) -> bool {
        let attribute_sectors = if u32::from_le(self.file_acl) != 0 {
            block_size / 512
        } else {
            0
        };
        self.is_symlink() && self.get_blocks() == attribute_sectors
    }

    /// Check if this is a FIFO (pipe)
    pub fn is_fifo(&self) -> bool {
        (self.get_mode() & EXT2_S_IFMT) == EXT2_S_IFIFO
    }

    /// Check if this is a socket
    pub fn is_socket(&self) -> bool {
        (self.get_mode() & EXT2_S_IFMT) == EXT2_S_IFSOCK
    }

    /// Get device information for device files
    /// Returns (major, minor) device numbers
    pub fn get_device_info(&self) -> Option<(u32, u32)> {
        if self.is_char_device() || self.is_block_device() {
            // In ext2, device info is stored in the first direct block pointer
            let device_id = u32::from_le(self.block[0]);
            let major = (device_id >> 8) & 0xFF;
            let minor = device_id & 0xFF;
            Some((major, minor))
        } else {
            None
        }
    }

    /// Read symbolic link target from inode
    ///
    /// This method handles both fast symlinks (target stored in block array)
    /// and slow symlinks (target stored in data blocks).
    ///
    /// # Arguments
    ///
    /// * `filesystem` - Reference to the ext2 filesystem for block reading
    ///
    /// # Returns
    ///
    /// The target path of the symbolic link, or an error if this is not a symlink
    /// or if the target cannot be read.
    pub fn read_symlink_target(
        &self,
        filesystem: &super::Ext2FileSystem,
    ) -> Result<String, FileSystemError> {
        // Check if this is actually a symbolic link
        if !self.is_symlink() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::NotSupported,
                "Not a symbolic link",
            ));
        }

        let size = self.get_size() as usize;

        if self.is_fast_symlink(filesystem.block_size) {
            if size > 60 {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::InvalidData,
                    "Inline symlink target exceeds inode storage",
                ));
            }
            // Fast symlink: target path is stored in inode.block array
            let inode_bytes = unsafe {
                core::slice::from_raw_parts(
                    self as *const Self as *const u8,
                    core::mem::size_of::<Self>(),
                )
            };
            // Block array starts at offset 40 in the inode structure
            let block_start_offset = 40;
            let block_bytes = &inode_bytes[block_start_offset..block_start_offset + 60];
            let target_bytes = &block_bytes[..size];

            String::from_utf8(target_bytes.to_vec()).map_err(|_| {
                FileSystemError::new(
                    FileSystemErrorKind::InvalidData,
                    "Invalid UTF-8 in symlink target",
                )
            })
        } else {
            // Slow symlink: target path is stored in data blocks
            if size >= filesystem.block_size as usize {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::InvalidData,
                    "Symlink target exceeds one data block",
                ));
            }
            let first_block = u32::from_le(self.block[0]);
            if first_block == 0 {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::InvalidData,
                    "Symlink has no data block",
                ));
            }

            // Read the block containing the target path
            let block_sector = filesystem.block_to_sector(first_block as u64);
            let request = Box::new(crate::device::block::request::BlockIORequest {
                request_type: crate::device::block::request::BlockIORequestType::Read,
                sector: block_sector as usize,
                sector_count: (filesystem.block_size / 512) as usize,
                head: 0,
                cylinder: 0,
                buffer: vec![0u8; filesystem.block_size as usize],
            });

            let results = filesystem.block_device.submit_requests(vec![request]);

            let block_data = if let Some(result) = results.first() {
                match &result.result {
                    Ok(_) => result.request.buffer.clone(),
                    Err(_) => {
                        return Err(FileSystemError::new(
                            FileSystemErrorKind::IoError,
                            "Failed to read symlink data block",
                        ));
                    }
                }
            } else {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::IoError,
                    "No result from symlink data block read",
                ));
            };

            let target_bytes = &block_data[..size];
            String::from_utf8(target_bytes.to_vec()).map_err(|_| {
                FileSystemError::new(
                    FileSystemErrorKind::InvalidData,
                    "Invalid UTF-8 in symlink target",
                )
            })
        }
    }
}

/// ext2 Directory Entry
///
/// Directory entries are stored as variable-length records within directory data blocks.
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct Ext2DirectoryEntryRaw {
    /// Inode number
    pub inode: u32,
    /// Record length
    pub rec_len: u16,
    /// Name length
    pub name_len: u8,
    /// File type (ext2 revision 1.0 and later)
    pub file_type: u8,
    // Name follows this header
}

impl Ext2DirectoryEntryRaw {
    /// Parse directory entry from raw bytes using unsafe type conversion
    pub fn from_bytes(data: &[u8]) -> Result<Self, FileSystemError> {
        if data.len() < mem::size_of::<Self>() {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Insufficient data for ext2 directory entry header",
            ));
        }

        // Use unsafe cast for efficiency since the directory entry header is packed and fixed-size
        let entry = unsafe { *(data.as_ptr() as *const Self) };

        Ok(entry)
    }

    /// Get inode number
    pub fn get_inode(&self) -> u32 {
        u32::from_le(self.inode)
    }

    /// Get record length
    pub fn get_rec_len(&self) -> u16 {
        u16::from_le(self.rec_len)
    }

    /// Get name length
    pub fn get_name_len(&self) -> u8 {
        self.name_len
    }

    /// Get file type
    pub fn get_file_type(&self) -> u8 {
        self.file_type
    }
}

/// Complete directory entry with name
#[derive(Debug, Clone)]
pub struct Ext2DirectoryEntry {
    pub entry: Ext2DirectoryEntryRaw,
    pub name: String,
}

impl Ext2DirectoryEntry {
    /// Parse a complete directory entry with name from raw bytes
    pub fn from_bytes(data: &[u8]) -> Result<Self, FileSystemError> {
        if data.len() < 8 {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Insufficient data for ext2 directory entry",
            ));
        }

        let entry = Ext2DirectoryEntryRaw::from_bytes(data)?;

        if data.len() < 8 + entry.name_len as usize {
            return Err(FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Insufficient data for directory entry name",
            ));
        }

        let name_bytes = &data[8..8 + entry.name_len as usize];
        let name = String::from_utf8(name_bytes.to_vec()).map_err(|_| {
            FileSystemError::new(
                FileSystemErrorKind::InvalidData,
                "Invalid UTF-8 in directory entry name",
            )
        })?;

        Ok(Self { entry, name })
    }

    pub fn name_str(&self) -> Result<String, FileSystemError> {
        Ok(self.name.clone())
    }
}

// Ensure structures have correct sizes
// Note: Ext2Superblock is flexible in size but we define minimum 1024 bytes
// const _: () = assert!(mem::size_of::<Ext2Superblock>() >= 1024);
