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

use host::{Dir, Status};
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
    ffi::{CStr, CString, OsStr},
    io,
    os::fd::{AsRawFd, OwnedFd},
    sync::{Arc, Mutex, OnceLock, RwLock, Weak},
};

/// Shares by name.
fn shares() -> &'static RwLock<BTreeMap<String, Dir>> {
    static SHARES: OnceLock<RwLock<BTreeMap<String, Dir>>> = OnceLock::new();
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
    let share = Dir::share(path, read_only)?;
    shares().write().unwrap().insert(name.to_owned(), share);
    Ok(())
}

/// Stop sharing `name`. Files the guest has open stay open.
pub fn remove_share(name: &str) {
    shares().write().unwrap().remove(name);
}

/// Register the `hostfs` filesystem driver with the kernel.
pub fn register() {
    host::raise_descriptor_limit();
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
        libc::EMFILE | libc::ENFILE => FileSystemErrorKind::Busy,
        _ => FileSystemErrorKind::IoError,
    };
    FileSystemError::new(kind, "hostfs")
}

fn invalid(message: &'static str) -> FileSystemError {
    FileSystemError::new(FileSystemErrorKind::InvalidOperation, message)
}

fn read_only() -> FileSystemError {
    FileSystemError::new(FileSystemErrorKind::ReadOnly, "hostfs: read-only share")
}

/// The guest identity shown as every file's owner.
fn caller() -> ActiveIdentity {
    InodeAccess::for_creation(0).owner
}

/// An inode number unique across shares on different host volumes.
fn file_id(inode: u64, device: u64) -> u64 {
    inode ^ device.rotate_left(40)
}

fn status_id(status: &Status) -> u64 {
    file_id(status.0.st_ino as u64, status.0.st_dev as u64)
}

fn fd_status(fd: &OwnedFd) -> io::Result<Status> {
    let mut status = unsafe { std::mem::zeroed::<libc::stat>() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut status) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Status(status))
}

/// The metadata of a host entry; `target` is a link's target.
fn metadata(status: &Status, target: Option<String>) -> FileMetadata {
    let file_type = match status.kind() {
        libc::S_IFDIR => FileType::Directory,
        libc::S_IFREG => FileType::RegularFile,
        libc::S_IFLNK => FileType::SymbolicLink(target.unwrap_or_default()),
        libc::S_IFIFO => FileType::Pipe,
        _ => FileType::Unknown,
    };
    let seconds = |value: libc::time_t| u64::try_from(value).unwrap_or(0);
    FileMetadata {
        file_type,
        size: usize::try_from(status.0.st_size).unwrap_or(0),
        permissions: FilePermission::Inode(InodeAccess {
            owner: caller(),
            mode: u32::from(status.0.st_mode) & 0o7777,
        }),
        created_time: seconds(status.0.st_birthtime),
        modified_time: seconds(status.0.st_mtime),
        accessed_time: seconds(status.0.st_atime),
        file_id: status_id(status),
        link_count: u32::from(status.0.st_nlink),
    }
}

pub struct HostFs {
    id: FileSystemId,
    root: Arc<HostNode>,
}

/// Where a node is.
enum Place {
    /// hostfs's own root, which lists the shares.
    Root,
    /// A share's own directory.
    Share(Dir),
    /// An entry of a shared directory, by its name there. A directory keeps
    /// its own descriptor, so the entries below it need no path walk.
    Entry {
        parent: Arc<dyn VfsNode>,
        name: CString,
        directory: Option<Dir>,
    },
}

pub struct HostNode {
    filesystem: Weak<HostFs>,
    place: Place,
    /// The host inode this node was looked up as; a different inode under
    /// the same name later is a different file.
    id: u64,
    /// A descriptor of this file while it is open, for its status once its
    /// name is gone or names another file.
    open: Mutex<Weak<OwnedFd>>,
}

impl HostNode {
    fn of(node: &Arc<dyn VfsNode>) -> Result<&HostNode, FileSystemError> {
        node.as_any()
            .downcast_ref::<HostNode>()
            .ok_or_else(|| invalid("hostfs: node of another filesystem"))
    }

    /// This node's own directory, when it is a shared directory.
    fn directory(&self) -> Option<&Dir> {
        match &self.place {
            Place::Share(directory) => Some(directory),
            Place::Entry { directory, .. } => directory.as_ref(),
            Place::Root => None,
        }
    }

    /// The directory holding this entry, and its name there.
    fn entry(&self) -> Option<(&Dir, &CStr)> {
        match &self.place {
            Place::Entry { parent, name, .. } => {
                Some((HostNode::of(parent).ok()?.directory()?, name.as_c_str()))
            }
            _ => None,
        }
    }

    fn status(&self) -> io::Result<Status> {
        let named = match (self.directory(), self.entry()) {
            (Some(directory), _) => return directory.own_status(),
            (None, Some((parent, name))) => parent.status(name),
            (None, None) => return Err(io::Error::from_raw_os_error(libc::EINVAL)),
        };
        if named
            .as_ref()
            .is_ok_and(|status| status_id(status) == self.id)
        {
            return named;
        }
        // Removed or replaced since it was looked up: an open descriptor
        // still has this file.
        match self.open.lock().unwrap().upgrade() {
            Some(fd) => fd_status(&fd),
            None => named,
        }
    }

    fn shared(&self) -> Result<(), FileSystemError> {
        match self.place {
            Place::Root => Err(FileSystemError::new(
                FileSystemErrorKind::PermissionDenied,
                "hostfs: the root lists the host's shares",
            )),
            _ => Ok(()),
        }
    }

    /// Change this node: a directory through its own descriptor, anything
    /// else by its name in its directory.
    fn change(
        &self,
        change: impl FnOnce(&Dir, Option<&CStr>) -> io::Result<()>,
    ) -> Result<(), FileSystemError> {
        self.shared()?;
        match (self.directory(), self.entry()) {
            (Some(directory), _) => change(directory, None),
            (None, Some((parent, name))) => change(parent, Some(name)),
            (None, None) => Err(io::Error::from_raw_os_error(libc::EINVAL)),
        }
        .map_err(error)
    }
}

impl HostFs {
    pub fn new() -> Arc<Self> {
        Arc::new_cyclic(|filesystem| Self {
            id: FileSystemId::new(),
            root: Arc::new(HostNode {
                filesystem: filesystem.clone(),
                place: Place::Root,
                id: 1,
                open: Mutex::new(Weak::new()),
            }),
        })
    }

    fn share(&self, directory: Dir) -> Result<Arc<HostNode>, FileSystemError> {
        let status = directory.own_status().map_err(error)?;
        Ok(Arc::new(HostNode {
            filesystem: self.root.filesystem.clone(),
            place: Place::Share(directory),
            id: status_id(&status),
            open: Mutex::new(Weak::new()),
        }))
    }

    /// The node of `name` in the directory `parent`.
    fn entry(
        &self,
        parent: &Arc<dyn VfsNode>,
        name: CString,
    ) -> Result<Arc<HostNode>, FileSystemError> {
        let directory = Self::directory_of(parent)?;
        let status = directory.status(&name).map_err(error)?;
        let own = if status.kind() == libc::S_IFDIR {
            Some(directory.directory(&name).map_err(error)?)
        } else {
            None
        };
        Ok(Arc::new(HostNode {
            filesystem: self.root.filesystem.clone(),
            id: status_id(&status),
            place: Place::Entry {
                parent: parent.clone(),
                name,
                directory: own,
            },
            open: Mutex::new(Weak::new()),
        }))
    }

    /// The shared directory `node`, where a guest may name entries.
    fn directory_of(node: &Arc<dyn VfsNode>) -> Result<&Dir, FileSystemError> {
        let host = HostNode::of(node)?;
        if matches!(host.place, Place::Root) {
            return Err(FileSystemError::new(
                FileSystemErrorKind::PermissionDenied,
                "hostfs: shares are added by the host",
            ));
        }
        host.directory()
            .ok_or_else(|| FileSystemError::new(FileSystemErrorKind::NotADirectory, "hostfs"))
    }

    fn name(name: &str) -> Result<CString, FileSystemError> {
        host::name(name).map_err(|_| invalid("hostfs: invalid name"))
    }
}

impl VfsNode for HostNode {
    fn cached_name_is_current(&self) -> bool {
        match self.entry() {
            Some((parent, name)) => parent
                .status(name)
                .is_ok_and(|status| status_id(&status) == self.id),
            None => true,
        }
    }

    fn id(&self) -> u64 {
        self.id
    }

    fn filesystem(&self) -> Option<Weak<dyn FileSystemOperations>> {
        Some(self.filesystem.clone() as Weak<dyn FileSystemOperations>)
    }

    fn metadata(&self) -> Result<FileMetadata, FileSystemError> {
        if matches!(self.place, Place::Root) {
            return Ok(FileMetadata {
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
            });
        }
        let status = self.status().map_err(error)?;
        let target = (status.kind() == libc::S_IFLNK).then(|| self.read_link().unwrap_or_default());
        Ok(metadata(&status, target))
    }

    fn set_mode(&self, mode: u32) -> Result<(), FileSystemError> {
        self.change(|directory, name| directory.set_mode(name, mode))
    }

    fn set_owner_identity(
        &self,
        _principal: Option<Principal>,
        _group: Option<Group>,
    ) -> Result<(), FileSystemError> {
        // Files belong to the host user; a guest's chown changes nothing.
        self.shared()
    }

    fn set_times(&self, times: FileTimeUpdate) -> Result<(), FileSystemError> {
        self.change(|directory, name| directory.set_times(name, times.accessed, times.modified))
    }

    fn read_link(&self) -> Result<String, FileSystemError> {
        let (parent, name) = self
            .entry()
            .ok_or_else(|| invalid("hostfs: not a symbolic link"))?;
        let target = parent.read_link(name).map_err(error)?;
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
        let host = HostNode::of(parent)?;
        if name == ".." {
            return Ok(match &host.place {
                Place::Entry { parent, .. } => parent.clone(),
                _ => self.root.clone(),
            });
        }
        if matches!(host.place, Place::Root) {
            let share = shares()
                .read()
                .unwrap()
                .get(name.as_str())
                .cloned()
                .ok_or_else(|| {
                    FileSystemError::new(FileSystemErrorKind::NotFound, "hostfs: no such share")
                })?;
            return Ok(self.share(share)?);
        }
        Ok(self.entry(parent, Self::name(name)?)?)
    }

    fn open(
        &self,
        node: &Arc<dyn VfsNode>,
        flags: u32,
    ) -> Result<Arc<dyn FileObject>, FileSystemError> {
        let host = HostNode::of(node)?;
        if matches!(host.place, Place::Root) || host.directory().is_some() {
            return Ok(Arc::new(HostDirectory {
                node: node.clone(),
                position: Mutex::new(0),
                entries: Mutex::new(None),
            }));
        }
        let (parent, name) = host.entry().ok_or_else(|| invalid("hostfs: not a file"))?;
        let access = match flags & 0x3 {
            0 => libc::O_RDONLY,
            1 => libc::O_WRONLY,
            _ => libc::O_RDWR,
        };
        // O_APPEND
        let append = flags & 0x400 != 0;
        let fd = parent
            .open_file(name, access | if append { libc::O_APPEND } else { 0 })
            .map_err(error)?;
        let fd = Arc::new(fd);
        *host.open.lock().unwrap() = Arc::downgrade(&fd);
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
        let directory = Self::directory_of(parent)?;
        let host_name = Self::name(name)?;
        match &file_type {
            FileType::RegularFile => directory.create_file(&host_name, mode),
            FileType::Directory => directory.create_directory(&host_name, mode),
            FileType::SymbolicLink(target) => directory.create_link(&host_name, OsStr::new(target)),
            _ => {
                return Err(FileSystemError::new(
                    FileSystemErrorKind::NotSupported,
                    "hostfs holds files, directories and symbolic links only",
                ));
            }
        }
        .map_err(error)?;
        Ok(self.entry(parent, host_name)?)
    }

    fn remove(&self, parent: &Arc<dyn VfsNode>, name: &String) -> Result<(), FileSystemError> {
        Self::directory_of(parent)?
            .remove(&Self::name(name)?)
            .map_err(error)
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
        if matches!(host.place, Place::Root) {
            for (name, share) in shares().read().unwrap().iter() {
                let id = share
                    .own_status()
                    .map(|status| status_id(&status))
                    .unwrap_or(0);
                entries.push(entry(name.clone(), FileType::Directory, id));
            }
            return Ok(entries);
        }
        let directory = host
            .directory()
            .ok_or_else(|| FileSystemError::new(FileSystemErrorKind::NotADirectory, "hostfs"))?;
        let device = directory.own_status().map_err(error)?.0.st_dev as u64;
        // The listing tells each entry's kind and inode; only an entry whose
        // kind it leaves out is looked at on its own.
        for listed in directory.list().map_err(error)? {
            let Ok(name) = String::from_utf8(listed.name) else {
                continue;
            };
            let kind = match listed.kind {
                0 => match host::name(&name).and_then(|host_name| directory.status(&host_name)) {
                    Ok(status) => status.kind(),
                    // Removed since the listing.
                    Err(_) => continue,
                },
                kind => kind,
            };
            let file_type = match kind {
                libc::S_IFDIR => FileType::Directory,
                libc::S_IFREG => FileType::RegularFile,
                libc::S_IFLNK => FileType::SymbolicLink(String::new()),
                libc::S_IFIFO => FileType::Pipe,
                _ => FileType::Unknown,
            };
            entries.push(entry(name, file_type, file_id(listed.inode, device)));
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
        let directory = Self::directory_of(link_parent)?;
        let link = Self::name(link_name)?;
        let (existing_directory, existing) = HostNode::of(target)?
            .entry()
            .ok_or_else(|| invalid("hostfs: cannot link a directory"))?;
        if directory.read_only {
            return Err(read_only());
        }
        existing_directory
            .hard_link(existing, directory, &link)
            .map_err(error)?;
        Ok(self.entry(link_parent, link)?)
    }

    fn rename(
        &self,
        old_parent: &Arc<dyn VfsNode>,
        old_name: &String,
        new_parent: &Arc<dyn VfsNode>,
        new_name: &String,
    ) -> Result<(), FileSystemError> {
        let from = Self::directory_of(old_parent)?;
        let to = Self::directory_of(new_parent)?;
        if to.read_only {
            return Err(read_only());
        }
        from.rename(&Self::name(old_name)?, to, &Self::name(new_name)?)
            .map_err(error)
    }
}

/// An open host file. Reads and writes go to the host at once.
struct HostFile {
    node: Arc<dyn VfsNode>,
    fd: Arc<OwnedFd>,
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

    /// The open file's own status, whatever its name is now.
    fn status(&self) -> Result<Status, StreamError> {
        fd_status(&self.fd).map_err(stream_error)
    }

    fn size(&self) -> Result<u64, StreamError> {
        Ok(u64::try_from(self.status()?.0.st_size).unwrap_or(0))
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
        // A file renamed or removed since it was opened is still this one.
        Ok(metadata(&self.status()?, None))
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
    /// The listing being read, taken when reading starts at the beginning.
    entries: Mutex<Option<Vec<DirectoryEntryInternal>>>,
}

impl StreamOps for HostDirectory {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, StreamError> {
        let mut position = self.position.lock().unwrap();
        let mut listing = self.entries.lock().unwrap();
        if *position == 0 || listing.is_none() {
            let filesystem = self
                .node
                .filesystem()
                .and_then(|filesystem| filesystem.upgrade())
                .ok_or(StreamError::IoError)?;
            *listing = Some(filesystem.readdir(&self.node).map_err(StreamError::from)?);
        }
        let entries = listing.as_ref().unwrap();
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
