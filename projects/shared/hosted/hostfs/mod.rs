//! hostfs: directories of the host shown in the guest's VFS.
//!
//! The host process registers shares by name ([`add_share`]); the guest
//! mounts `hostfs` once and sees each share as a directory of its root. A
//! guest names shares, never host paths, and [`host`] keeps every access
//! inside its share.
//!
//! Reads and writes go straight to the host, so changes made on the host show
//! at once. The guest is shown as the owner of every file (ownership on the
//! host is the host user's) and changing the owner succeeds without effect;
//! mode bits and times are the host's. Files can be mapped privately, which
//! copies each page from the host when it is first touched; shared mappings
//! are refused.

pub mod host;

use host::{Path, Share, Status};
use scarlet::{
    arch::Trapframe,
    fs::{
        DirectoryEntry, FileMetadata, FilePermission, FileSystemDriver, FileSystemError,
        FileSystemErrorKind, FileSystemType, FileTimeUpdate, FileType, SeekFrom,
        get_fs_driver_manager,
        vfs_v2::core::{DirectoryEntryInternal, FileSystemId, FileSystemOperations, VfsNode},
    },
    object::capability::{
        ControlOps, FileObject, MemoryMappingInfo, MemoryMappingOps, ReadyInterest, ReadySet,
        SelectWaitOutcome, Selectable, StreamError, StreamOps,
    },
    shield::{
        access::InodeAccess,
        identity::{ActiveIdentity, Group, Principal},
    },
};
use std::{
    any::Any,
    collections::BTreeMap,
    ffi::OsStr,
    io,
    os::fd::{AsRawFd, OwnedFd},
    sync::{Arc, Mutex, OnceLock, RwLock, Weak},
};

/// Shares by name, in the order the host added them.
fn shares() -> &'static RwLock<BTreeMap<String, Arc<Share>>> {
    static SHARES: OnceLock<RwLock<BTreeMap<String, Arc<Share>>>> = OnceLock::new();
    SHARES.get_or_init(Default::default)
}

/// Share the host directory `path` with the guest as `NAME` in hostfs.
/// Names are made of letters, digits, `.`, `_` and `-`.
pub fn add_share(name: &str, path: &std::path::Path, read_only: bool) -> io::Result<()> {
    let valid = !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if !valid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("share name {name:?} is not letters, digits, '.', '_' and '-'"),
        ));
    }
    let share = Arc::new(Share::open(path, read_only)?);
    shares().write().unwrap().insert(name.to_owned(), share);
    Ok(())
}

/// Register the `hostfs` filesystem driver with the kernel.
pub fn register() {
    get_fs_driver_manager().register_driver(Box::new(HostFsDriver));
}

fn error(error: io::Error) -> FileSystemError {
    let kind = match error.raw_os_error().unwrap_or(0) {
        libc::ENOENT => FileSystemErrorKind::NotFound,
        libc::EEXIST => FileSystemErrorKind::AlreadyExists,
        libc::EACCES | libc::EPERM => FileSystemErrorKind::PermissionDenied,
        libc::ENOTDIR => FileSystemErrorKind::NotADirectory,
        libc::EISDIR => FileSystemErrorKind::IsADirectory,
        libc::ENOTEMPTY => FileSystemErrorKind::DirectoryNotEmpty,
        libc::EXDEV => FileSystemErrorKind::CrossDevice,
        libc::EROFS => FileSystemErrorKind::ReadOnly,
        libc::ENOSPC | libc::EDQUOT => FileSystemErrorKind::NoSpace,
        libc::ELOOP => FileSystemErrorKind::TooManySymlinks,
        libc::EINVAL | libc::ENAMETOOLONG => FileSystemErrorKind::InvalidPath,
        libc::EBUSY => FileSystemErrorKind::Busy,
        _ => FileSystemErrorKind::IoError,
    };
    FileSystemError::new(kind, "hostfs")
}

fn invalid(message: &'static str) -> FileSystemError {
    FileSystemError::new(FileSystemErrorKind::InvalidOperation, message)
}

/// The guest identity shown as every file's owner.
fn caller() -> ActiveIdentity {
    InodeAccess::for_creation(0).owner
}

fn file_type(share: &Share, path: &Path, status: &Status) -> FileType {
    match status.kind() {
        libc::S_IFDIR => FileType::Directory,
        libc::S_IFREG => FileType::RegularFile,
        libc::S_IFLNK => FileType::SymbolicLink(
            share
                .read_link(path)
                .map(|target| String::from_utf8_lossy(&target).into_owned())
                .unwrap_or_default(),
        ),
        libc::S_IFIFO => FileType::Pipe,
        _ => FileType::Unknown,
    }
}

/// An inode number unique across shares on different host volumes.
fn file_id(status: &Status) -> u64 {
    (status.0.st_ino as u64) ^ ((status.0.st_dev as u64).rotate_left(40))
}

fn metadata(share: &Share, path: &Path, status: &Status) -> FileMetadata {
    let seconds = |value: libc::time_t| u64::try_from(value).unwrap_or(0);
    FileMetadata {
        file_type: file_type(share, path, status),
        size: usize::try_from(status.0.st_size).unwrap_or(0),
        permissions: FilePermission::Inode(InodeAccess {
            owner: caller(),
            mode: u32::from(status.0.st_mode) & 0o7777,
        }),
        created_time: seconds(status.0.st_birthtime),
        modified_time: seconds(status.0.st_mtime),
        accessed_time: seconds(status.0.st_atime),
        file_id: file_id(status),
        link_count: u32::from(status.0.st_nlink),
    }
}

pub struct HostFs {
    id: FileSystemId,
    root: Arc<HostNode>,
}

/// Where a node is: hostfs's own root, or a path in a share.
#[derive(Clone)]
enum Place {
    Root,
    Shared { share: Arc<Share>, path: Path },
}

pub struct HostNode {
    filesystem: Weak<HostFs>,
    place: Place,
    /// The host inode this node was looked up as; a different inode at the
    /// same path later is a different file.
    id: u64,
}

impl HostFs {
    pub fn new() -> Arc<Self> {
        Arc::new_cyclic(|filesystem| Self {
            id: FileSystemId::new(),
            root: Arc::new(HostNode {
                filesystem: filesystem.clone(),
                place: Place::Root,
                id: 1,
            }),
        })
    }

    fn node(&self, share: Arc<Share>, path: Path) -> Result<Arc<HostNode>, FileSystemError> {
        let status = share.status(&path).map_err(error)?;
        Ok(Arc::new(HostNode {
            filesystem: self.root.filesystem.clone(),
            id: file_id(&status),
            place: Place::Shared { share, path },
        }))
    }

    /// The share and path of `name` in the directory `parent`.
    fn child(
        &self,
        parent: &Arc<dyn VfsNode>,
        name: &str,
    ) -> Result<(Arc<Share>, Path), FileSystemError> {
        match &HostNode::of(parent)?.place {
            Place::Root => Err(FileSystemError::new(
                FileSystemErrorKind::PermissionDenied,
                "hostfs: shares are added by the host",
            )),
            Place::Shared { share, path } => Ok((
                share.clone(),
                path.child(name)
                    .ok_or_else(|| invalid("hostfs: invalid name"))?,
            )),
        }
    }
}

impl HostNode {
    fn of(node: &Arc<dyn VfsNode>) -> Result<&HostNode, FileSystemError> {
        node.as_any()
            .downcast_ref::<HostNode>()
            .ok_or_else(|| invalid("hostfs: node of another filesystem"))
    }

    fn shared(&self) -> Result<(&Arc<Share>, &Path), FileSystemError> {
        match &self.place {
            Place::Shared { share, path } => Ok((share, path)),
            Place::Root => Err(FileSystemError::new(
                FileSystemErrorKind::PermissionDenied,
                "hostfs: the root lists the host's shares",
            )),
        }
    }
}

impl VfsNode for HostNode {
    fn cached_name_is_current(&self) -> bool {
        match &self.place {
            Place::Root => true,
            Place::Shared { share, path } => share
                .status(path)
                .is_ok_and(|status| file_id(&status) == self.id),
        }
    }

    fn id(&self) -> u64 {
        self.id
    }

    fn filesystem(&self) -> Option<Weak<dyn FileSystemOperations>> {
        Some(self.filesystem.clone() as Weak<dyn FileSystemOperations>)
    }

    fn metadata(&self) -> Result<FileMetadata, FileSystemError> {
        match &self.place {
            Place::Root => Ok(FileMetadata {
                file_type: FileType::Directory,
                size: 0,
                permissions: FilePermission::Inode(InodeAccess {
                    owner: ActiveIdentity {
                        principal: Principal(0),
                        group: Group(0),
                    },
                    mode: 0o555,
                }),
                created_time: 0,
                modified_time: 0,
                accessed_time: 0,
                file_id: self.id,
                link_count: 2,
            }),
            Place::Shared { share, path } => {
                let status = share.status(path).map_err(error)?;
                Ok(metadata(share, path, &status))
            }
        }
    }

    fn set_mode(&self, mode: u32) -> Result<(), FileSystemError> {
        let (share, path) = self.shared()?;
        share.set_mode(path, mode).map_err(error)
    }

    fn set_owner_identity(
        &self,
        _principal: Option<Principal>,
        _group: Option<Group>,
    ) -> Result<(), FileSystemError> {
        // Files belong to the host user; a guest's chown changes nothing.
        self.shared().map(drop)
    }

    fn set_times(&self, times: FileTimeUpdate) -> Result<(), FileSystemError> {
        let (share, path) = self.shared()?;
        share
            .set_times(path, times.accessed, times.modified)
            .map_err(error)
    }

    fn read_link(&self) -> Result<String, FileSystemError> {
        let (share, path) = self.shared()?;
        let target = share.read_link(path).map_err(error)?;
        String::from_utf8(target).map_err(|_| invalid("hostfs: link target is not UTF-8"))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl FileSystemOperations for HostFs {
    fn fs_id(&self) -> FileSystemId {
        self.id
    }

    fn lookup(
        &self,
        parent: &Arc<dyn VfsNode>,
        name: &String,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        let node: Arc<HostNode> = match &HostNode::of(parent)?.place {
            Place::Root => {
                let share = shares()
                    .read()
                    .unwrap()
                    .get(name.as_str())
                    .cloned()
                    .ok_or_else(|| {
                        FileSystemError::new(FileSystemErrorKind::NotFound, "hostfs: no such share")
                    })?;
                self.node(share, Path::root())?
            }
            Place::Shared { share, path } if name == ".." => match path.parent() {
                Some(parent) => self.node(share.clone(), parent)?,
                None => self.root.clone(),
            },
            Place::Shared { share, path } => self.node(
                share.clone(),
                path.child(name)
                    .ok_or_else(|| invalid("hostfs: invalid name"))?,
            )?,
        };
        Ok(node)
    }

    fn open(
        &self,
        node: &Arc<dyn VfsNode>,
        flags: u32,
    ) -> Result<Arc<dyn FileObject>, FileSystemError> {
        let host = HostNode::of(node)?;
        if host.metadata()?.file_type == FileType::Directory {
            return Ok(Arc::new(HostDirectory {
                node: node.clone(),
                position: Mutex::new(0),
            }));
        }
        let (share, path) = host.shared()?;
        let access = match flags & 0x3 {
            0 => libc::O_RDONLY,
            1 => libc::O_WRONLY,
            _ => libc::O_RDWR,
        };
        // O_APPEND
        let append = flags & 0x400 != 0;
        let fd = share
            .open_file(path, access | if append { libc::O_APPEND } else { 0 })
            .map_err(error)?;
        Ok(Arc::new(HostFile {
            node: node.clone(),
            fd,
            append,
            position: Mutex::new(0),
        }))
    }

    fn create(
        &self,
        parent: &Arc<dyn VfsNode>,
        name: &String,
        file_type: FileType,
        mode: u32,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        let (share, path) = self.child(parent, name)?;
        match &file_type {
            FileType::RegularFile => share.create_file(&path, mode),
            FileType::Directory => share.create_directory(&path, mode),
            FileType::SymbolicLink(target) => share.create_link(&path, OsStr::new(target)),
            _ => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "hostfs holds files, directories and symbolic links only",
                ));
            }
        }
        .map_err(error)?;
        Ok(self.node(share, path)?)
    }

    fn remove(&self, parent: &Arc<dyn VfsNode>, name: &String) -> Result<(), FileSystemError> {
        let (share, path) = self.child(parent, name)?;
        share.remove(&path).map_err(error)
    }

    fn readdir(
        &self,
        node: &Arc<dyn VfsNode>,
    ) -> Result<Vec<DirectoryEntryInternal>, FileSystemError> {
        let host = HostNode::of(node)?;
        let entry = |name: String, file_type: FileType, file_id: u64| DirectoryEntryInternal {
            name,
            file_type,
            file_id,
        };
        let mut entries = vec![
            entry(String::from("."), FileType::Directory, host.id),
            entry(String::from(".."), FileType::Directory, 0),
        ];
        match &host.place {
            Place::Root => {
                for (name, share) in shares().read().unwrap().iter() {
                    let id = share
                        .status(&Path::root())
                        .map(|status| file_id(&status))
                        .unwrap_or(0);
                    entries.push(entry(name.clone(), FileType::Directory, id));
                }
            }
            Place::Shared { share, path } => {
                for (name, _) in share.list(path).map_err(error)? {
                    let Ok(name) = String::from_utf8(name) else {
                        continue;
                    };
                    let Some(child) = path.child(&name) else {
                        continue;
                    };
                    // A name removed since the listing is left out.
                    let Ok(status) = share.status(&child) else {
                        continue;
                    };
                    let file_type = file_type(share, &child, &status);
                    entries.push(entry(name, file_type, file_id(&status)));
                }
            }
        }
        Ok(entries)
    }

    fn root_node(&self) -> Arc<dyn VfsNode> {
        self.root.clone()
    }

    fn name(&self) -> &str {
        "hostfs"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn create_hardlink(
        &self,
        link_parent: &Arc<dyn VfsNode>,
        link_name: &String,
        target: &Arc<dyn VfsNode>,
    ) -> Result<Arc<dyn VfsNode>, FileSystemError> {
        let (share, link) = self.child(link_parent, link_name)?;
        let (target_share, existing) = HostNode::of(target)?.shared()?;
        if !Arc::ptr_eq(&share, target_share) {
            return Err(FileSystemError::new(
                FileSystemErrorKind::CrossDevice,
                "hostfs",
            ));
        }
        share.hard_link(existing, &link).map_err(error)?;
        Ok(self.node(share, link)?)
    }

    fn rename(
        &self,
        old_parent: &Arc<dyn VfsNode>,
        old_name: &String,
        new_parent: &Arc<dyn VfsNode>,
        new_name: &String,
    ) -> Result<(), FileSystemError> {
        let (share, from) = self.child(old_parent, old_name)?;
        let (other, to) = self.child(new_parent, new_name)?;
        if !Arc::ptr_eq(&share, &other) {
            return Err(FileSystemError::new(
                FileSystemErrorKind::CrossDevice,
                "hostfs",
            ));
        }
        share.rename(&from, &to).map_err(error)
    }
}

/// An open host file. Reads and writes go to the host at once.
struct HostFile {
    node: Arc<dyn VfsNode>,
    fd: OwnedFd,
    append: bool,
    position: Mutex<u64>,
}

fn stream_error(error: io::Error) -> StreamError {
    StreamError::from(self::error(error))
}

impl HostFile {
    fn pread(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, StreamError> {
        let offset = libc::off_t::try_from(offset).map_err(|_| StreamError::InvalidArgument)?;
        let read = unsafe {
            libc::pread(
                self.fd.as_raw_fd(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                offset,
            )
        };
        if read < 0 {
            return Err(stream_error(io::Error::last_os_error()));
        }
        Ok(read as usize)
    }

    fn pwrite(&self, offset: u64, buffer: &[u8]) -> Result<usize, StreamError> {
        let offset = libc::off_t::try_from(offset).map_err(|_| StreamError::InvalidArgument)?;
        let written = unsafe {
            libc::pwrite(
                self.fd.as_raw_fd(),
                buffer.as_ptr().cast(),
                buffer.len(),
                offset,
            )
        };
        if written < 0 {
            return Err(stream_error(io::Error::last_os_error()));
        }
        Ok(written as usize)
    }

    fn size(&self) -> Result<u64, StreamError> {
        let mut status = unsafe { std::mem::zeroed::<libc::stat>() };
        if unsafe { libc::fstat(self.fd.as_raw_fd(), &mut status) } < 0 {
            return Err(stream_error(io::Error::last_os_error()));
        }
        Ok(u64::try_from(status.st_size).unwrap_or(0))
    }
}

impl StreamOps for HostFile {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        let mut position = self.position.lock().unwrap();
        let read = self.pread(*position, buffer)?;
        *position += read as u64;
        Ok(read)
    }

    fn write(&self, buffer: &[u8]) -> Result<usize, StreamError> {
        if self.append {
            return self.append(buffer);
        }
        let mut position = self.position.lock().unwrap();
        let written = self.pwrite(*position, buffer)?;
        *position += written as u64;
        Ok(written)
    }
}

impl ControlOps for HostFile {
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("hostfs files take no control operations")
    }
}

/// Private mappings are demand-filled from `read_at` by the hosted kernel's
/// private file views, page by page as they are first touched. A shared
/// mapping would have to see the host's later writes, so it is refused.
impl MemoryMappingOps for HostFile {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<MemoryMappingInfo, &'static str> {
        Err("hostfs files can be mapped privately only")
    }
}

impl Selectable for HostFile {
    fn current_ready(&self, interest: ReadyInterest) -> ReadySet {
        let mut ready = ReadySet::none();
        ready.read = interest.read;
        ready.write = interest.write;
        ready
    }

    fn wait_until_ready(
        &self,
        _interest: ReadyInterest,
        _trapframe: &mut Trapframe,
        _timeout_ticks: Option<u64>,
        _min_wait_ticks: u64,
    ) -> SelectWaitOutcome {
        SelectWaitOutcome::Ready
    }

    fn is_nonblocking(&self) -> bool {
        true
    }
}

impl FileObject for HostFile {
    fn seek(&self, whence: SeekFrom) -> Result<u64, StreamError> {
        let mut position = self.position.lock().unwrap();
        let target = match whence {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(offset) => position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.size()?.checked_add_signed(offset),
        };
        *position = target.ok_or(StreamError::InvalidArgument)?;
        Ok(*position)
    }

    fn metadata(&self) -> Result<FileMetadata, StreamError> {
        self.node.metadata().map_err(StreamError::from)
    }

    fn set_times(&self, times: FileTimeUpdate) -> Result<(), StreamError> {
        self.node.set_times(times).map_err(StreamError::from)
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, StreamError> {
        self.pread(offset, buffer)
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> Result<usize, StreamError> {
        self.pwrite(offset, buffer)
    }

    fn supports_append(&self) -> bool {
        true
    }

    fn append(&self, buffer: &[u8]) -> Result<usize, StreamError> {
        // Only an O_APPEND descriptor picks the end and writes there in one
        // step, so a host process appending at the same time loses nothing.
        let mut position = self.position.lock().unwrap();
        if !self.append {
            let end = self.size()?;
            let written = self.pwrite(end, buffer)?;
            *position = end + written as u64;
            return Ok(written);
        }
        let written =
            unsafe { libc::write(self.fd.as_raw_fd(), buffer.as_ptr().cast(), buffer.len()) };
        if written < 0 {
            return Err(stream_error(io::Error::last_os_error()));
        }
        *position = self.size()?;
        Ok(written as usize)
    }

    fn truncate(&self, size: u64) -> Result<(), StreamError> {
        let size = libc::off_t::try_from(size).map_err(|_| StreamError::InvalidArgument)?;
        if unsafe { libc::ftruncate(self.fd.as_raw_fd(), size) } < 0 {
            return Err(stream_error(io::Error::last_os_error()));
        }
        Ok(())
    }

    fn sync(&self) -> Result<(), StreamError> {
        if unsafe { libc::fsync(self.fd.as_raw_fd()) } < 0 {
            return Err(stream_error(io::Error::last_os_error()));
        }
        Ok(())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// An open hostfs directory, read as a snapshot taken when reading starts.
struct HostDirectory {
    node: Arc<dyn VfsNode>,
    position: Mutex<usize>,
}

impl StreamOps for HostDirectory {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        let filesystem = self
            .node
            .filesystem()
            .and_then(|filesystem| filesystem.upgrade())
            .ok_or(StreamError::IoError)?;
        let entries = filesystem.readdir(&self.node).map_err(StreamError::from)?;
        let mut position = self.position.lock().unwrap();
        let Some(internal) = entries.get(*position) else {
            return Ok(0);
        };
        let entry = DirectoryEntry::from_internal(&scarlet::fs::DirectoryEntryInternal {
            name: internal.name.clone(),
            file_type: internal.file_type.clone(),
            size: 0,
            file_id: internal.file_id,
            metadata: None,
        });
        let size = entry.entry_size();
        if buffer.len() < size {
            return Err(StreamError::InvalidArgument);
        }
        let bytes = unsafe {
            std::slice::from_raw_parts((&entry as *const DirectoryEntry).cast::<u8>(), size)
        };
        buffer[..size].copy_from_slice(bytes);
        *position += 1;
        Ok(size)
    }

    fn write(&self, _buffer: &[u8]) -> Result<usize, StreamError> {
        Err(StreamError::NotSupported)
    }
}

impl ControlOps for HostDirectory {
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("hostfs directories take no control operations")
    }
}

impl MemoryMappingOps for HostDirectory {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<MemoryMappingInfo, &'static str> {
        Err("directories cannot be mapped")
    }

    fn supports_mmap(&self) -> bool {
        false
    }
}

impl Selectable for HostDirectory {
    fn current_ready(&self, interest: ReadyInterest) -> ReadySet {
        let mut ready = ReadySet::none();
        ready.read = interest.read;
        ready
    }

    fn wait_until_ready(
        &self,
        _interest: ReadyInterest,
        _trapframe: &mut Trapframe,
        _timeout_ticks: Option<u64>,
        _min_wait_ticks: u64,
    ) -> SelectWaitOutcome {
        SelectWaitOutcome::Ready
    }

    fn is_nonblocking(&self) -> bool {
        true
    }
}

impl FileObject for HostDirectory {
    fn seek(&self, whence: SeekFrom) -> Result<u64, StreamError> {
        let mut position = self.position.lock().unwrap();
        match whence {
            SeekFrom::Start(offset) => {
                *position = usize::try_from(offset).map_err(|_| StreamError::InvalidArgument)?
            }
            _ => return Err(StreamError::NotSupported),
        }
        Ok(*position as u64)
    }

    fn metadata(&self) -> Result<FileMetadata, StreamError> {
        self.node.metadata().map_err(StreamError::from)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct HostFsDriver;

impl FileSystemDriver for HostFsDriver {
    fn name(&self) -> &'static str {
        "hostfs"
    }

    fn filesystem_type(&self) -> FileSystemType {
        FileSystemType::Virtual
    }

    fn create_from_option_string(
        &self,
        _options: &str,
    ) -> Result<Arc<dyn FileSystemOperations>, FileSystemError> {
        Ok(HostFs::new())
    }
}
