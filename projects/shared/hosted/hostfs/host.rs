//! Host file access confined to a shared directory.
//!
//! A share is reached only through directory descriptors: the share's own,
//! and each directory below it opened from its parent's descriptor by a single
//! name, without following a symbolic link. Every other operation names one
//! entry of such a directory. [`name`] refuses `.`, `..` and names with `/`,
//! so nothing a guest names leads outside the share, and a symbolic link is
//! reported as one for the guest to resolve. Working from descriptors also
//! spares the host from walking a path for each operation.

use std::{
    ffi::{CStr, CString, OsStr},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    sync::Arc,
};

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

/// `text` as the name of one directory entry, or EINVAL.
pub fn name(text: &str) -> io::Result<CString> {
    if text.is_empty() || text == "." || text == ".." || text.contains('/') {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    CString::new(text).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

/// What an entry is on the host, without following a final link.
#[derive(Clone, Copy, Debug)]
pub struct Status(pub libc::stat);

impl Status {
    pub fn kind(&self) -> libc::mode_t {
        self.0.st_mode & libc::S_IFMT
    }
}

/// An entry listed in a directory, with what the listing tells of it.
pub struct Listed {
    pub name: Vec<u8>,
    /// `S_IFDIR`, `S_IFREG`, `S_IFLNK` and so on, or 0 when unknown.
    pub kind: libc::mode_t,
    pub inode: u64,
}

/// A directory of a share, open on the host. It stays this directory if the
/// host renames it, as an inode does.
#[derive(Clone, Debug)]
pub struct Dir {
    fd: Arc<OwnedFd>,
    pub read_only: bool,
}

impl Dir {
    /// Share the directory at `path`, which may itself be reached through
    /// links: the person sharing it chose it.
    pub fn share(path: &std::path::Path, read_only: bool) -> io::Result<Self> {
        let path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        let fd = check(unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        Ok(Self {
            fd: Arc::new(unsafe { OwnedFd::from_raw_fd(fd) }),
            read_only,
        })
    }

    fn writable(&self) -> io::Result<()> {
        if self.read_only {
            Err(io::Error::from_raw_os_error(libc::EROFS))
        } else {
            Ok(())
        }
    }

    fn raw(&self) -> libc::c_int {
        self.fd.as_raw_fd()
    }

    /// This directory's own status.
    pub fn own_status(&self) -> io::Result<Status> {
        let mut status = unsafe { std::mem::zeroed::<libc::stat>() };
        check(unsafe { libc::fstat(self.raw(), &mut status) })?;
        Ok(Status(status))
    }

    pub fn status(&self, name: &CStr) -> io::Result<Status> {
        let mut status = unsafe { std::mem::zeroed::<libc::stat>() };
        check(unsafe {
            libc::fstatat(
                self.raw(),
                name.as_ptr(),
                &mut status,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })?;
        Ok(Status(status))
    }

    /// The directory `name`; a link is refused, not followed.
    pub fn directory(&self, name: &CStr) -> io::Result<Self> {
        let fd = check(unsafe {
            libc::openat(
                self.raw(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        })?;
        Ok(Self {
            fd: Arc::new(unsafe { OwnedFd::from_raw_fd(fd) }),
            read_only: self.read_only,
        })
    }

    pub fn read_link(&self, name: &CStr) -> io::Result<Vec<u8>> {
        let mut buffer = vec![0u8; libc::PATH_MAX as usize];
        let length = unsafe {
            libc::readlinkat(
                self.raw(),
                name.as_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        if length < 0 {
            return Err(io::Error::last_os_error());
        }
        buffer.truncate(length as usize);
        Ok(buffer)
    }

    /// The entries of this directory, `.` and `..` left out.
    pub fn list(&self) -> io::Result<Vec<Listed>> {
        // A descriptor of its own, so the listing starts at the beginning.
        let fd = check(unsafe {
            libc::openat(
                self.raw(),
                c".".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            let error = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(error);
        }
        let mut entries = Vec::new();
        loop {
            let entry = unsafe { libc::readdir(stream) };
            if entry.is_null() {
                break;
            }
            let entry = unsafe { &*entry };
            let name = unsafe { CStr::from_ptr(entry.d_name.as_ptr()) }.to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            let kind = match entry.d_type {
                libc::DT_DIR => libc::S_IFDIR,
                libc::DT_LNK => libc::S_IFLNK,
                libc::DT_REG => libc::S_IFREG,
                libc::DT_FIFO => libc::S_IFIFO,
                _ => 0,
            };
            entries.push(Listed {
                name: name.to_vec(),
                kind,
                inode: entry.d_ino,
            });
        }
        unsafe { libc::closedir(stream) };
        Ok(entries)
    }

    /// Open the file `name`; `flags` are host `open` flags without creation.
    pub fn open_file(&self, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
        if flags & libc::O_ACCMODE != libc::O_RDONLY {
            self.writable()?;
        }
        let fd = check(unsafe {
            libc::openat(
                self.raw(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        })?;
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub fn create_file(&self, name: &CStr, mode: u32) -> io::Result<()> {
        self.writable()?;
        let fd = check(unsafe {
            libc::openat(
                self.raw(),
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                (mode & 0o7777) as libc::c_uint,
            )
        })?;
        drop(unsafe { OwnedFd::from_raw_fd(fd) });
        Ok(())
    }

    pub fn create_directory(&self, name: &CStr, mode: u32) -> io::Result<()> {
        self.writable()?;
        check(unsafe { libc::mkdirat(self.raw(), name.as_ptr(), (mode & 0o7777) as libc::mode_t) })
            .map(drop)
    }

    pub fn create_link(&self, name: &CStr, target: &OsStr) -> io::Result<()> {
        self.writable()?;
        let target = CString::new(target.as_bytes())
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        check(unsafe { libc::symlinkat(target.as_ptr(), self.raw(), name.as_ptr()) }).map(drop)
    }

    pub fn remove(&self, name: &CStr) -> io::Result<()> {
        self.writable()?;
        let flags = if self.status(name)?.kind() == libc::S_IFDIR {
            libc::AT_REMOVEDIR
        } else {
            0
        };
        check(unsafe { libc::unlinkat(self.raw(), name.as_ptr(), flags) }).map(drop)
    }

    pub fn rename(&self, from: &CStr, to_directory: &Dir, to: &CStr) -> io::Result<()> {
        self.writable()?;
        check(unsafe { libc::renameat(self.raw(), from.as_ptr(), to_directory.raw(), to.as_ptr()) })
            .map(drop)
    }

    pub fn hard_link(&self, existing: &CStr, to_directory: &Dir, link: &CStr) -> io::Result<()> {
        self.writable()?;
        check(unsafe {
            libc::linkat(
                self.raw(),
                existing.as_ptr(),
                to_directory.raw(),
                link.as_ptr(),
                0,
            )
        })
        .map(drop)
    }

    /// Change the mode of `name`, or of this directory for None.
    pub fn set_mode(&self, name: Option<&CStr>, mode: u32) -> io::Result<()> {
        self.writable()?;
        let mode = (mode & 0o7777) as libc::mode_t;
        check(match name {
            None => unsafe { libc::fchmod(self.raw(), mode) },
            Some(name) => unsafe { libc::fchmodat(self.raw(), name.as_ptr(), mode, 0) },
        })
        .map(drop)
    }

    /// Set the access and modification times of `name`, or of this
    /// directory for None, in seconds; None leaves a time as it is.
    pub fn set_times(
        &self,
        name: Option<&CStr>,
        accessed: Option<u64>,
        modified: Option<u64>,
    ) -> io::Result<()> {
        self.writable()?;
        let time = |seconds: Option<u64>| match seconds {
            Some(seconds) => libc::timespec {
                tv_sec: seconds as libc::time_t,
                tv_nsec: 0,
            },
            None => libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_OMIT,
            },
        };
        let times = [time(accessed), time(modified)];
        check(match name {
            None => unsafe { libc::futimens(self.raw(), times.as_ptr()) },
            Some(name) => unsafe {
                libc::utimensat(
                    self.raw(),
                    name.as_ptr(),
                    times.as_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            },
        })
        .map(drop)
    }
}

/// Raise this process's soft limit on open descriptors to its hard limit:
/// hostfs keeps a descriptor for each directory the guest holds on to, and
/// macOS starts processes at 256.
pub fn raise_descriptor_limit() {
    let mut limit = unsafe { std::mem::zeroed::<libc::rlimit>() };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    // macOS refuses a soft limit above OPEN_MAX (10240, <sys/syslimits.h>).
    const OPEN_MAX: libc::rlim_t = 10240;
    let ceiling = if cfg!(target_os = "macos") {
        limit.rlim_max.min(OPEN_MAX)
    } else {
        limit.rlim_max
    };
    if limit.rlim_cur < ceiling {
        limit.rlim_cur = ceiling;
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn scratch(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("hostfs-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("share/inner")).unwrap();
        std::fs::write(path.join("secret"), b"outside").unwrap();
        path
    }

    fn n(text: &str) -> CString {
        name(text).unwrap()
    }

    #[test]
    fn names_are_single_components() {
        for bad in ["", ".", "..", "a/b", "a\0b"] {
            assert!(name(bad).is_err(), "{bad:?}");
        }
        assert!(name("a.b").is_ok());
    }

    #[test]
    fn links_never_lead_outside_the_share() {
        let base = scratch("links");
        let share = Dir::share(&base.join("share"), false).unwrap();
        symlink(base.join("secret"), base.join("share/absolute")).unwrap();
        symlink("../secret", base.join("share/relative")).unwrap();
        symlink(&base, base.join("share/up")).unwrap();

        // A link is reported as one, with its target, and never opened.
        for link in ["absolute", "relative", "up"] {
            assert_eq!(share.status(&n(link)).unwrap().kind(), libc::S_IFLNK);
            assert!(share.open_file(&n(link), libc::O_RDONLY).is_err(), "{link}");
            assert!(share.directory(&n(link)).is_err(), "{link}");
        }
        assert_eq!(share.read_link(&n("relative")).unwrap(), b"../secret");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn files_are_made_changed_and_removed_on_the_host() {
        let base = scratch("files");
        let share = Dir::share(&base.join("share"), false).unwrap();
        let inner = share.directory(&n("inner")).unwrap();
        inner.create_file(&n("file"), 0o640).unwrap();
        assert!(inner.create_file(&n("file"), 0o640).is_err());
        std::fs::write(base.join("share/inner/file"), b"from the host").unwrap();
        let status = inner.status(&n("file")).unwrap();
        assert_eq!(status.kind(), libc::S_IFREG);
        assert_eq!(status.0.st_size, 13);
        inner.set_mode(Some(&n("file")), 0o600).unwrap();
        assert_eq!(inner.status(&n("file")).unwrap().0.st_mode & 0o777, 0o600);
        inner
            .set_times(Some(&n("file")), None, Some(1_000_000))
            .unwrap();
        assert_eq!(inner.status(&n("file")).unwrap().0.st_mtime, 1_000_000);

        // The listing tells kinds and inodes without a status of each entry.
        let listed = share.list().unwrap();
        let entry = listed.iter().find(|entry| entry.name == b"inner").unwrap();
        assert_eq!(entry.kind, libc::S_IFDIR);
        assert_eq!(entry.inode, share.status(&n("inner")).unwrap().0.st_ino);

        inner.rename(&n("file"), &share, &n("moved")).unwrap();
        let names: Vec<_> = share
            .list()
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert!(names.contains(&b"moved".to_vec()) && names.contains(&b"inner".to_vec()));
        share.remove(&n("moved")).unwrap();
        share.remove(&n("inner")).unwrap();
        assert!(share.list().unwrap().is_empty());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_directory_stays_itself_when_the_host_renames_it() {
        let base = scratch("renamed");
        let share = Dir::share(&base.join("share"), false).unwrap();
        let inner = share.directory(&n("inner")).unwrap();
        std::fs::rename(base.join("share/inner"), base.join("share/elsewhere")).unwrap();
        inner.create_file(&n("file"), 0o644).unwrap();
        assert!(base.join("share/elsewhere/file").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_read_only_share_refuses_changes() {
        let base = scratch("read-only");
        let share = Dir::share(&base.join("share"), true).unwrap();
        let error = share.create_file(&n("file"), 0o644).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EROFS));
        assert!(share.remove(&n("inner")).is_err());
        // Directories below a read-only share are read-only too.
        let inner = share.directory(&n("inner")).unwrap();
        assert!(inner.create_file(&n("file"), 0o644).is_err());
        assert!(base.join("share/inner").is_dir());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
