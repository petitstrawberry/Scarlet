//! Memory of a POSIX host: shared files and anonymous mappings.

#[cfg(target_vendor = "apple")]
use std::sync::atomic::Ordering;
use std::{
    ffi::c_void,
    fs::File,
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, RawFd},
    ptr::NonNull,
};

/// An unnamed shared file.
pub struct Backing(File);

impl Backing {
    pub fn new(len: usize) -> io::Result<Self> {
        let len = libc::off_t::try_from(len).map_err(|_| io::ErrorKind::InvalidInput)?;
        create_backing(len).map(Self)
    }

    /// Map the first `len` bytes readable and writable, at `address` if given.
    ///
    /// # Safety
    /// The caller owns the pages at `address`, which the mapping replaces.
    pub(crate) unsafe fn map(
        &self,
        address: Option<NonNull<c_void>>,
        len: usize,
    ) -> io::Result<NonNull<c_void>> {
        let fixed = if address.is_some() {
            libc::MAP_FIXED
        } else {
            0
        };
        let address = address.map_or(std::ptr::null_mut(), NonNull::as_ptr);
        // SAFETY: as the caller promises.
        mapped(unsafe {
            libc::mmap(
                address,
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | fixed,
                self.0.as_raw_fd(),
                0,
            )
        })
    }
}

impl AsFd for Backing {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl AsRawFd for Backing {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

fn mapped(address: *mut c_void) -> io::Result<NonNull<c_void>> {
    if address == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    NonNull::new(address).ok_or_else(|| io::Error::other("Memory mapped at the null address"))
}

/// Reserve address space without memory.
pub(crate) fn reserve(len: usize) -> io::Result<NonNull<c_void>> {
    // SAFETY: A fresh anonymous mapping has no file or fixed address.
    mapped(unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    })
}

/// Give part of a reservation private memory.
///
/// # Safety
/// The caller owns the range.
pub(crate) unsafe fn commit(address: NonNull<c_void>, len: usize) -> io::Result<()> {
    // SAFETY: as the caller promises.
    let result =
        unsafe { libc::mprotect(address.as_ptr(), len, libc::PROT_READ | libc::PROT_WRITE) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// # Safety
/// The caller owns the range and no longer uses it.
pub(crate) unsafe fn unmap(address: NonNull<c_void>, len: usize) {
    // SAFETY: as the caller promises.
    unsafe { libc::munmap(address.as_ptr(), len) };
}

#[cfg(target_os = "linux")]
fn create_backing(len: libc::off_t) -> io::Result<File> {
    let fd = unsafe { libc::memfd_create(c"scarlet-ram".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let backing = unsafe { File::from_raw_fd(fd) };
    backing.set_len(len as u64)?;
    Ok(backing)
}

#[cfg(target_os = "ios")]
fn create_backing(len: libc::off_t) -> io::Result<File> {
    use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt, sync::atomic::AtomicU64};

    static NEXT_ARENA: AtomicU64 = AtomicU64::new(0);
    let temp = std::env::temp_dir();
    let backing = loop {
        let next = NEXT_ARENA.fetch_add(1, Ordering::Relaxed);
        let path = temp.join(format!("scarlet-ram-{}-{next}", std::process::id()));
        // The iOS app sandbox supplies a private temporary directory. Keep
        // only the descriptor so frame aliases never depend on a pathname.
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => {
                std::fs::remove_file(path)?;
                break file;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    backing.set_len(len as u64)?;
    Ok(backing)
}

#[cfg(all(target_vendor = "apple", not(target_os = "ios")))]
fn create_backing(len: libc::off_t) -> io::Result<File> {
    use std::{ffi::CString, sync::atomic::AtomicU64};

    static NEXT_ARENA: AtomicU64 = AtomicU64::new(0);
    let backing = loop {
        let next = NEXT_ARENA
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| io::Error::other("RAM backing identifiers exhausted"))?;
        // Leave room for the PID and counter under Darwin's name limit.
        let name = CString::new(format!("/scar-{:x}-{next:x}", std::process::id())).unwrap();
        // SAFETY: name points to a NUL-terminated exclusive name. No other
        // process receives access through the namespace.
        let fd = unsafe {
            libc::shm_open(
                name.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                libc::c_uint::from(libc::S_IRUSR | libc::S_IWUSR),
            )
        };
        if fd < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(error);
        }
        // SAFETY: The new descriptor is uniquely owned. Unlink immediately so
        // future users can access it only through the descriptor.
        let file = unsafe { File::from_raw_fd(fd) };
        if unsafe { libc::shm_unlink(name.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        break file;
    };
    backing.set_len(len as u64)?;
    Ok(backing)
}
