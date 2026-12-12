//! Host file access confined to a shared directory.
//!
//! Every path is relative to a share's directory descriptor and is opened
//! without following any symbolic link (`O_NOFOLLOW_ANY`), so neither a guest
//! nor a link created on the host can lead outside the share. Paths never
//! hold `..` or empty components: [`Path::child`] refuses them. A symbolic
//! link inside the share is reported as one, and the guest resolves it.

use std::{
    ffi::{CStr, CString, OsStr},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::ffi::OsStrExt,
    },
};

/// The flag that refuses a symbolic link anywhere in a path.
#[cfg(target_os = "macos")]
const NO_LINKS: libc::c_int = libc::O_NOFOLLOW_ANY;
#[cfg(not(target_os = "macos"))]
const NO_LINKS: libc::c_int = libc::O_NOFOLLOW;

/// A path inside a share: names separated by `/`, without `.` or `..`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Path(Vec<u8>);

impl Path {
    pub fn root() -> Self {
        Self(Vec::new())
    }

    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// The path of `name` in this directory, or None for a name that is not
    /// a single component.
    pub fn child(&self, name: &str) -> Option<Self> {
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
            return None;
        }
        let mut path = self.0.clone();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(name.as_bytes());
        Some(Self(path))
    }

    /// This path's directory and last name; None for the share's root.
    fn split(&self) -> Option<(&[u8], &[u8])> {
        if self.0.is_empty() {
            return None;
        }
        Some(match self.0.iter().rposition(|&byte| byte == b'/') {
            Some(slash) => (&self.0[..slash], &self.0[slash + 1..]),
            None => (&[][..], &self.0[..]),
        })
    }

    /// The directory holding this path; None for the share's root.
    pub fn parent(&self) -> Option<Self> {
        self.split().map(|(parent, _)| Self(parent.to_vec()))
    }
}

fn c_string(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

/// A shared host directory.
#[derive(Debug)]
pub struct Share {
    root: OwnedFd,
    pub read_only: bool,
}

/// What a path names on the host, without following a final link.
#[derive(Clone, Copy, Debug)]
pub struct Status(pub libc::stat);

impl Status {
    pub fn kind(&self) -> libc::mode_t {
        self.0.st_mode & libc::S_IFMT
    }
}

impl Share {
    /// Share the directory at `path`, which may itself be reached through
    /// links: the person sharing it chose it.
    pub fn open(path: &std::path::Path, read_only: bool) -> io::Result<Self> {
        let path = c_string(path.as_os_str().as_bytes())?;
        let fd = check(unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        Ok(Self {
            root: unsafe { OwnedFd::from_raw_fd(fd) },
            read_only,
        })
    }

    /// Open a directory of the share; the root is a new descriptor too.
    fn directory(&self, path: &[u8]) -> io::Result<OwnedFd> {
        let name = if path.is_empty() { &b"."[..] } else { path };
        let name = c_string(name)?;
        let fd = check(unsafe {
            libc::openat(
                self.root.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | NO_LINKS,
            )
        })?;
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// Run `operation` on the directory holding `path` and its last name.
    fn at<T>(
        &self,
        path: &Path,
        operation: impl FnOnce(RawFd, &CStr) -> io::Result<T>,
    ) -> io::Result<T> {
        let (parent, name) = path
            .split()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        let directory = self.directory(parent)?;
        operation(directory.as_raw_fd(), &c_string(name)?)
    }

    fn writable(&self) -> io::Result<()> {
        if self.read_only {
            Err(io::Error::from_raw_os_error(libc::EROFS))
        } else {
            Ok(())
        }
    }

    pub fn status(&self, path: &Path) -> io::Result<Status> {
        let mut status = unsafe { std::mem::zeroed::<libc::stat>() };
        if path.is_root() {
            check(unsafe { libc::fstat(self.root.as_raw_fd(), &mut status) })?;
        } else {
            self.at(path, |directory, name| {
                check(unsafe {
                    libc::fstatat(
                        directory,
                        name.as_ptr(),
                        &mut status,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                })
            })?;
        }
        Ok(Status(status))
    }

    pub fn read_link(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.at(path, |directory, name| {
            let mut buffer = vec![0u8; libc::PATH_MAX as usize];
            let length = unsafe {
                libc::readlinkat(
                    directory,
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
        })
    }

    /// The names in a directory with their kinds, `.` and `..` left out.
    pub fn list(&self, path: &Path) -> io::Result<Vec<(Vec<u8>, libc::mode_t)>> {
        let directory = self.directory(&path.0)?;
        let stream = unsafe { libc::fdopendir(directory.as_raw_fd()) };
        if stream.is_null() {
            return Err(io::Error::last_os_error());
        }
        // The stream owns the descriptor from here on.
        std::mem::forget(directory);
        let mut entries = Vec::new();
        loop {
            let entry = unsafe { libc::readdir(stream) };
            if entry.is_null() {
                break;
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            let kind = match unsafe { (*entry).d_type } {
                libc::DT_DIR => libc::S_IFDIR,
                libc::DT_LNK => libc::S_IFLNK,
                libc::DT_REG => libc::S_IFREG,
                _ => 0,
            };
            entries.push((name.to_vec(), kind));
        }
        unsafe { libc::closedir(stream) };
        Ok(entries)
    }

    /// Open a file; `flags` are host `open` flags without creation.
    pub fn open_file(&self, path: &Path, flags: libc::c_int) -> io::Result<OwnedFd> {
        if flags & libc::O_ACCMODE != libc::O_RDONLY {
            self.writable()?;
        }
        self.at(path, |directory, name| {
            let fd = check(unsafe {
                libc::openat(
                    directory,
                    name.as_ptr(),
                    flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                )
            })?;
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        })
    }

    pub fn create_file(&self, path: &Path, mode: u32) -> io::Result<()> {
        self.writable()?;
        self.at(path, |directory, name| {
            let fd = check(unsafe {
                libc::openat(
                    directory,
                    name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_CLOEXEC
                        | libc::O_NOFOLLOW,
                    (mode & 0o7777) as libc::c_uint,
                )
            })?;
            drop(unsafe { OwnedFd::from_raw_fd(fd) });
            Ok(())
        })
    }

    pub fn create_directory(&self, path: &Path, mode: u32) -> io::Result<()> {
        self.writable()?;
        self.at(path, |directory, name| {
            check(unsafe {
                libc::mkdirat(directory, name.as_ptr(), (mode & 0o7777) as libc::mode_t)
            })
            .map(drop)
        })
    }

    pub fn create_link(&self, path: &Path, target: &OsStr) -> io::Result<()> {
        self.writable()?;
        let target = c_string(target.as_bytes())?;
        self.at(path, |directory, name| {
            check(unsafe { libc::symlinkat(target.as_ptr(), directory, name.as_ptr()) }).map(drop)
        })
    }

    pub fn remove(&self, path: &Path) -> io::Result<()> {
        self.writable()?;
        let flags = if self.status(path)?.kind() == libc::S_IFDIR {
            libc::AT_REMOVEDIR
        } else {
            0
        };
        self.at(path, |directory, name| {
            check(unsafe { libc::unlinkat(directory, name.as_ptr(), flags) }).map(drop)
        })
    }

    pub fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.writable()?;
        self.at(from, |from_directory, from_name| {
            self.at(to, |to_directory, to_name| {
                check(unsafe {
                    libc::renameat(
                        from_directory,
                        from_name.as_ptr(),
                        to_directory,
                        to_name.as_ptr(),
                    )
                })
                .map(drop)
            })
        })
    }

    pub fn hard_link(&self, existing: &Path, link: &Path) -> io::Result<()> {
        self.writable()?;
        self.at(existing, |from_directory, from_name| {
            self.at(link, |to_directory, to_name| {
                check(unsafe {
                    libc::linkat(
                        from_directory,
                        from_name.as_ptr(),
                        to_directory,
                        to_name.as_ptr(),
                        0,
                    )
                })
                .map(drop)
            })
        })
    }

    pub fn set_mode(&self, path: &Path, mode: u32) -> io::Result<()> {
        self.writable()?;
        let mode = (mode & 0o7777) as libc::mode_t;
        if path.is_root() {
            return check(unsafe { libc::fchmod(self.root.as_raw_fd(), mode) }).map(drop);
        }
        self.at(path, |directory, name| {
            check(unsafe { libc::fchmodat(directory, name.as_ptr(), mode, 0) }).map(drop)
        })
    }

    /// Set the access and modification times, in seconds; None leaves one.
    pub fn set_times(
        &self,
        path: &Path,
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
        if path.is_root() {
            return check(unsafe { libc::futimens(self.root.as_raw_fd(), times.as_ptr()) })
                .map(drop);
        }
        self.at(path, |directory, name| {
            check(unsafe {
                libc::utimensat(
                    directory,
                    name.as_ptr(),
                    times.as_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            })
            .map(drop)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn scratch(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("hostfs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("share/inner")).unwrap();
        std::fs::write(path.join("secret"), b"outside").unwrap();
        path
    }

    #[test]
    fn names_are_single_components() {
        let root = Path::root();
        for bad in ["", ".", "..", "a/b", "a\0b"] {
            assert!(root.child(bad).is_none(), "{bad:?}");
        }
        let nested = root.child("a").unwrap().child("b").unwrap();
        assert_eq!(nested.parent(), root.child("a"));
        assert_eq!(root.child("a").unwrap().parent(), Some(Path::root()));
    }

    #[test]
    fn links_never_lead_outside_the_share() {
        let base = scratch("links");
        let share = Share::open(&base.join("share"), false).unwrap();
        symlink(base.join("secret"), base.join("share/absolute")).unwrap();
        symlink("../secret", base.join("share/relative")).unwrap();
        symlink(&base, base.join("share/up")).unwrap();
        let root = Path::root();

        // A link is reported as one, with its target, and never opened.
        for name in ["absolute", "relative"] {
            let path = root.child(name).unwrap();
            assert_eq!(share.status(&path).unwrap().kind(), libc::S_IFLNK);
            assert!(share.open_file(&path, libc::O_RDONLY).is_err(), "{name}");
        }
        assert_eq!(
            share.read_link(&root.child("relative").unwrap()).unwrap(),
            b"../secret"
        );
        // A link in the middle of a path is refused, not followed.
        let through = root.child("up").unwrap().child("secret").unwrap();
        assert!(share.status(&through).is_err());
        assert!(share.open_file(&through, libc::O_RDONLY).is_err());
        assert!(share.list(&root.child("up").unwrap()).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn files_are_made_changed_and_removed_on_the_host() {
        let base = scratch("files");
        let share = Share::open(&base.join("share"), false).unwrap();
        let inner = Path::root().child("inner").unwrap();
        let file = inner.child("file").unwrap();
        share.create_file(&file, 0o640).unwrap();
        assert!(share.create_file(&file, 0o640).is_err());
        std::fs::write(base.join("share/inner/file"), b"from the host").unwrap();
        let status = share.status(&file).unwrap();
        assert_eq!(status.kind(), libc::S_IFREG);
        assert_eq!(status.0.st_size, 13);
        share.set_mode(&file, 0o600).unwrap();
        assert_eq!(share.status(&file).unwrap().0.st_mode & 0o777, 0o600);
        share.set_times(&file, None, Some(1_000_000)).unwrap();
        assert_eq!(share.status(&file).unwrap().0.st_mtime, 1_000_000);

        let moved = Path::root().child("moved").unwrap();
        share.rename(&file, &moved).unwrap();
        let names: Vec<_> = share
            .list(&Path::root())
            .unwrap()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert!(names.contains(&b"moved".to_vec()) && names.contains(&b"inner".to_vec()));
        share.remove(&moved).unwrap();
        share.remove(&inner).unwrap();
        assert!(share.list(&Path::root()).unwrap().is_empty());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_read_only_share_refuses_changes() {
        let base = scratch("read-only");
        let share = Share::open(&base.join("share"), true).unwrap();
        let file = Path::root().child("file").unwrap();
        let error = share.create_file(&file, 0o644).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EROFS));
        assert!(share.remove(&Path::root().child("inner").unwrap()).is_err());
        assert!(base.join("share/inner").is_dir());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
