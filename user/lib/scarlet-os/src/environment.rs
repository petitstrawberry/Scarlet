//! Execution Environments and capability-scoped filesystem views.
//!
//! The kernel does not select a rootfs layout. An administrator builds views,
//! registers one per ABI, seals the map, then explicitly spawns or execs an
//! already-open executable. Queries return use-only handles; they do not grant
//! mount authority. Management handles are close-on-exec by default.
//!
//! Environment isolation covers filesystem views and explicit handle transfer,
//! not PID, network, IPC, users, or a complete security sandbox.

extern crate alloc;
use crate::{
    Handle,
    ffi::str_to_cstr_bytes,
    handle::{HandleError, HandleResult},
};
use alloc::vec::Vec;
use core::convert::Infallible;
pub use scarlet_abi::environment::SpawnPlacement;
use scarlet_abi::{RawEnvironmentExec, RawEnvironmentHandleMapping, RawEnvironmentSpawn};
use scarlet_sys::{Syscall, syscall0, syscall1, syscall2, syscall3, syscall4, syscall5, syscall6};

/// One file capability to publish in a View. Access is 1 for read, 2 for write,
/// or 3 for both; the kernel rejects authority absent from the source handle.
/// Without a file the entry is an empty directory, a place to mount beneath.
pub struct FilePublication<'a> {
    pub name: &'a str,
    pub file: Option<&'a Handle>,
    pub access: u32,
}

/// Mount-event relationships, configured independently from Environment.
#[repr(usize)]
#[derive(Clone, Copy, Debug)]
pub enum MountPropagation {
    Private = 0,
    Shared = 1,
    Downstream = 2,
}

fn cstring(value: &str) -> HandleResult<Vec<u8>> {
    str_to_cstr_bytes(value).map_err(|_| HandleError::InvalidParameter)
}
fn result(value: usize) -> HandleResult<usize> {
    if value == usize::MAX {
        Err(HandleError::SystemError(-1))
    } else {
        Ok(value)
    }
}
fn handle(value: usize) -> HandleResult<Handle> {
    let raw = result(value)? as i32;
    // SAFETY: the successful syscall returned a new owned descriptor.
    unsafe { Handle::from_raw(raw) }
}

/// A retained mount-namespace capability. Capture does not grant mount authority.
#[derive(Debug)]
pub struct MountNamespace(Handle);
impl MountNamespace {
    pub fn current() -> HandleResult<Self> {
        // SAFETY: no pointer arguments; returns a new close-on-exec capability.
        handle(unsafe { syscall0(Syscall::MountNamespaceCurrent) }).map(Self)
    }
    /// Capture a namespace-local descendant PID without joining it. Requires
    /// mount management authority and retains a close-on-exec capability.
    pub fn capture_descendant(pid: u32) -> HandleResult<Self> {
        // SAFETY: the kernel validates visibility, live ancestry and authority.
        handle(unsafe { syscall1(Syscall::MountNamespaceCaptureDescendant, pid as usize) })
            .map(Self)
    }
    pub fn from_handle(handle: Handle) -> HandleResult<Self> {
        if handle.object_info().object_type
            != crate::handle::introspection::KernelObjectType::MountNamespace
        {
            return Err(HandleError::InvalidParameter);
        }
        Ok(Self(handle))
    }
    pub fn as_handle(&self) -> &Handle {
        &self.0
    }
    /// Re-resolve cwd in the selected destination View. Requires native mount
    /// authority and a filesystem context not shared with another live task.
    pub fn join(&self) -> HandleResult<()> {
        // SAFETY: the kernel validates the borrowed capability and current Environment.
        result(unsafe { syscall1(Syscall::MountNamespaceJoin, self.0.as_raw() as usize) })
            .map(|_| ())
    }
    pub fn identity(&self) -> HandleResult<u64> {
        let mut id = 0u64;
        // SAFETY: fixed eight-byte output remains writable throughout the call.
        result(unsafe {
            syscall2(
                Syscall::MountNamespaceIdentity,
                self.0.as_raw() as usize,
                &mut id as *mut u64 as usize,
            )
        })?;
        Ok(u64::from_le(id))
    }
}

/// A filesystem root and mount topology, without a working directory.
#[derive(Debug)]
pub struct VfsView(Handle);
impl VfsView {
    /// Adopt a transferred view handle without changing its authority.
    pub fn from_handle(handle: Handle) -> HandleResult<Self> {
        if handle.object_info().object_type
            != crate::handle::introspection::KernelObjectType::VfsView
        {
            return Err(HandleError::InvalidParameter);
        }
        Ok(Self(handle))
    }
    /// Create a filesystem-backed view. Requires existing construction authority.
    pub fn create(fstype: &str, options: &str) -> HandleResult<Self> {
        let fstype = cstring(fstype)?;
        let options = cstring(options)?;
        // SAFETY: both C strings remain valid for the synchronous syscall.
        handle(unsafe {
            syscall2(
                Syscall::VfsViewCreate,
                fstype.as_ptr() as usize,
                options.as_ptr() as usize,
            )
        })
        .map(Self)
    }
    /// Query the active view without acquiring mount authority.
    pub fn current() -> HandleResult<Self> {
        // SAFETY: no pointer arguments.
        handle(unsafe { syscall1(Syscall::VfsViewCurrent, 0) }).map(Self)
    }
    /// Obtain the bootstrap grant, or duplicate existing current-view authority.
    pub fn current_admin() -> HandleResult<Self> {
        // SAFETY: the kernel checks authority; no pointer arguments.
        handle(unsafe { syscall1(Syscall::VfsViewCurrent, 1) }).map(Self)
    }
    pub fn as_handle(&self) -> &Handle {
        &self.0
    }
    fn raw(&self) -> usize {
        self.0.as_raw() as usize
    }
    /// Copy mount topology, sharing filesystem data; requires source administration.
    pub fn clone_mounts(&self) -> HandleResult<Self> {
        // SAFETY: the live handle is checked by the kernel.
        handle(unsafe { syscall1(Syscall::VfsViewClone, self.raw()) }).map(Self)
    }
    /// Make a new view rooted at a source directory, without recursive bind mounts.
    pub fn rooted_at(&self, path: &str) -> HandleResult<Self> {
        let path = cstring(path)?;
        // SAFETY: borrowed handle and C string are valid through the call.
        handle(unsafe { syscall2(Syscall::VfsViewRoot, self.raw(), path.as_ptr() as usize) })
            .map(Self)
    }
    /// Make a new view rooted at a directory opened through any view, without
    /// recursive bind mounts. Requires this view to be a writable builder.
    /// `restrictions` (`scarlet_abi::fs::VFS_MOUNT_*`) are added to those the
    /// directory's mount already has.
    pub fn rooted_at_directory(&self, directory: &Handle, restrictions: u32) -> HandleResult<Self> {
        // SAFETY: both handles are borrowed for the synchronous call.
        handle(unsafe {
            syscall3(
                Syscall::VfsViewRootDirectory,
                self.raw(),
                directory.as_raw() as usize,
                restrictions as usize,
            )
        })
        .map(Self)
    }
    /// Create a two-layer overlay root. Compose these to add more lower layers.
    pub fn overlay(
        lower: &Self,
        lower_path: &str,
        upper: Option<(&Self, &str)>,
    ) -> HandleResult<Self> {
        let lower_path = cstring(lower_path)?;
        let upper_path = cstring(upper.map_or("", |(_, path)| path))?;
        // SAFETY: source handles and strings remain live; absent upper uses -1.
        handle(unsafe {
            syscall4(
                Syscall::VfsViewOverlay,
                lower.raw(),
                lower_path.as_ptr() as usize,
                upper.map_or(usize::MAX, |(view, _)| view.raw()),
                upper_path.as_ptr() as usize,
            )
        })
        .map(Self)
    }
    /// Make a new view rooted at an overlay of directories opened through any
    /// view, `lowers` topmost first, with an optional writable `upper` layer.
    /// Requires this view to be a writable builder. At most 128 lowers.
    pub fn overlay_directories(
        &self,
        upper: Option<(&Self, &str)>,
        lowers: &[&Handle],
    ) -> HandleResult<Self> {
        let upper_path = cstring(upper.map_or("", |(_, path)| path))?;
        let lowers: Vec<u32> = lowers.iter().map(|handle| handle.as_raw() as u32).collect();
        // SAFETY: the handles, path and array stay live for the synchronous
        // call; an absent upper is -1.
        handle(unsafe {
            syscall5(
                Syscall::VfsViewOverlayDirectories,
                self.raw(),
                upper.map_or(usize::MAX, |(view, _)| view.raw()),
                upper_path.as_ptr() as usize,
                lowers.as_ptr() as usize,
                lowers.len(),
            )
        })
        .map(Self)
    }
    /// Open with native VFS flags, marking the returned handle close-on-exec.
    /// Like VfsOpen, creation requires O_CREAT | O_EXCL; O_CREAT alone only opens.
    pub fn open(&self, path: &str, flags: u32) -> HandleResult<Handle> {
        let path = cstring(path)?;
        // SAFETY: the kernel validates open flags and the scoped path.
        handle(unsafe {
            syscall3(
                Syscall::VfsViewOpen,
                self.raw(),
                path.as_ptr() as usize,
                flags as usize,
            )
        })
    }
    pub fn create_directory(&self, path: &str) -> HandleResult<()> {
        let path = cstring(path)?;
        // SAFETY: the scoped path remains live for the call.
        result(unsafe {
            syscall2(
                Syscall::VfsViewCreateDirectory,
                self.raw(),
                path.as_ptr() as usize,
            )
        })
        .map(|_| ())
    }
    /// Mount below this view's root; replacing a root requires a new view.
    pub fn mount(&self, target: &str, fstype: &str, options: &str) -> HandleResult<()> {
        let target = cstring(target)?;
        let fstype = cstring(fstype)?;
        let options = cstring(options)?;
        // SAFETY: all strings and the capability are borrowed for the entire call.
        result(unsafe {
            syscall4(
                Syscall::VfsViewMount,
                self.raw(),
                target.as_ptr() as usize,
                fstype.as_ptr() as usize,
                options.as_ptr() as usize,
            )
        })
        .map(|_| ())
    }
    /// Mount with immutable VFS_MOUNT_* restrictions. Unknown bits are rejected.
    pub fn mount_restricted(
        &self,
        target: &str,
        fstype: &str,
        options: &str,
        restrictions: u32,
    ) -> HandleResult<()> {
        let target = cstring(target)?;
        let fstype = cstring(fstype)?;
        let options = cstring(options)?;
        // SAFETY: capability and strings remain live throughout the call.
        result(unsafe {
            syscall5(
                Syscall::VfsViewMountRestricted,
                self.raw(),
                target.as_ptr() as usize,
                fstype.as_ptr() as usize,
                options.as_ptr() as usize,
                restrictions as usize,
            )
        })
        .map(|_| ())
    }

    /// Configure native mount-event flow. Fresh independent Views start private.
    pub fn set_propagation(
        &self,
        target: &str,
        mode: MountPropagation,
        recursive: bool,
    ) -> HandleResult<()> {
        let target = cstring(target)?;
        // SAFETY: the capability and pathname stay borrowed throughout the call.
        result(unsafe {
            syscall4(
                Syscall::VfsViewSetPropagation,
                self.raw(),
                target.as_ptr() as usize,
                mode as usize,
                usize::from(recursive),
            )
        })
        .map(|_| ())
    }
    /// Bind with a snapshot of all submounts; future events follow source propagation.
    pub fn bind_recursive(
        &self,
        target: &str,
        source: &Self,
        source_path: &str,
    ) -> HandleResult<()> {
        let target = cstring(target)?;
        let path = cstring(source_path)?;
        // SAFETY: both capabilities and pathnames stay live throughout the call.
        result(unsafe {
            syscall4(
                Syscall::VfsViewBindRecursive,
                self.raw(),
                target.as_ptr() as usize,
                source.raw(),
                path.as_ptr() as usize,
            )
        })
        .map(|_| ())
    }
    /// Bind, adding `restrictions` (`scarlet_abi::fs::VFS_MOUNT_*`) to every
    /// mount the bind makes visible. With `recursive`, submounts are bound
    /// too, each restricted.
    pub fn bind_restricted(
        &self,
        target: &str,
        source: &Self,
        source_path: &str,
        restrictions: u32,
        recursive: bool,
    ) -> HandleResult<()> {
        let target = cstring(target)?;
        let path = cstring(source_path)?;
        // SAFETY: both capabilities and pathnames stay live throughout the call.
        result(unsafe {
            syscall6(
                Syscall::VfsViewBindRestricted,
                self.raw(),
                target.as_ptr() as usize,
                source.raw(),
                path.as_ptr() as usize,
                restrictions as usize,
                usize::from(recursive),
            )
        })
        .map(|_| ())
    }
    /// Non-recursive bind. Shared submounts must be bound explicitly.
    pub fn bind(&self, target: &str, source: &Self, source_path: &str) -> HandleResult<()> {
        let target = cstring(target)?;
        let source_path = cstring(source_path)?;
        // SAFETY: source/destination handles and C strings remain live.
        result(unsafe {
            syscall4(
                Syscall::VfsViewBind,
                self.raw(),
                target.as_ptr() as usize,
                source.raw(),
                source_path.as_ptr() as usize,
            )
        })
        .map(|_| ())
    }
    /// Publish up to 64 borrowed file capabilities beneath an existing directory.
    /// The immutable mount retains sources; opens share their cursor and control
    /// state. Each entry's access is intersected with its source handle authority.
    /// Publication is atomic, and the mount can be removed with `unmount`.
    pub fn publish_files(&self, target: &str, files: &[FilePublication<'_>]) -> HandleResult<()> {
        if files.is_empty() || files.len() > 64 {
            return Err(HandleError::InvalidParameter);
        }
        let target = cstring(target)?;
        let names: Vec<_> = files
            .iter()
            .map(|file| cstring(file.name))
            .collect::<HandleResult<_>>()?;
        let records: Vec<_> = files
            .iter()
            .zip(&names)
            .map(|(file, name)| scarlet_abi::RawFilePublication {
                name: name.as_ptr() as u64,
                handle: file.file.map_or(u32::MAX, |handle| handle.as_raw() as u32),
                access: if file.file.is_some() { file.access } else { 0 },
            })
            .collect();
        // SAFETY: all source handles, C strings and initialized records remain
        // borrowed for the complete synchronous call; no ownership is transferred.
        result(unsafe {
            syscall4(
                Syscall::VfsViewPublishFiles,
                self.raw(),
                target.as_ptr() as usize,
                records.as_ptr() as usize,
                records.len(),
            )
        })
        .map(|_| ())
    }
    pub fn unmount(&self, path: &str) -> HandleResult<()> {
        let path = cstring(path)?;
        // SAFETY: the path remains live; the kernel checks management authority.
        result(unsafe { syscall2(Syscall::VfsViewUnmount, self.raw(), path.as_ptr() as usize) })
            .map(|_| ())
    }
}

/// An ABI-to-view map. Sealing prevents subsequent slot edits, not file writes.
#[derive(Debug)]
pub struct Environment(Handle);
/// A borrowed handle explicitly transferred into the new image.
pub struct HandleMapping<'a> {
    pub source: &'a Handle,
    pub target: u32,
}

/// Optional configuration applied before the child runs.
#[derive(Debug, Default, Clone, Copy)]
pub struct SpawnOptions<'a> {
    pub abi: Option<&'a str>,
    pub placement: SpawnPlacement,
}

impl Environment {
    /// Run processes later placed in this Environment as `principal` and
    /// `group` with these supplementary groups and no authority. Requires
    /// the authority to change identity.
    pub fn set_identity(&self, principal: u32, group: u32, groups: &[u32]) -> HandleResult<()> {
        // SAFETY: the group slice is borrowed through the synchronous copy.
        result(unsafe {
            syscall5(
                Syscall::EnvironmentSetIdentity,
                self.raw(),
                principal as usize,
                group as usize,
                groups.as_ptr() as usize,
                groups.len(),
            )
        })
        .map(|_| ())
    }

    /// Let processes placed in this Environment keep `authority` (bits of
    /// `scarlet_abi::shield::authority`) in its identity, set first. Only
    /// authority the caller holds can be granted.
    pub fn set_authority(&self, authority: u32) -> HandleResult<()> {
        // SAFETY: scalar arguments only.
        result(unsafe {
            syscall2(
                Syscall::EnvironmentSetAuthority,
                self.raw(),
                authority as usize,
            )
        })
        .map(|_| ())
    }

    /// Adopt a transferred Environment handle without changing its authority.
    pub fn from_handle(handle: Handle) -> HandleResult<Self> {
        if handle.object_info().object_type
            != crate::handle::introspection::KernelObjectType::Environment
        {
            return Err(HandleError::InvalidParameter);
        }
        Ok(Self(handle))
    }
    pub fn create() -> HandleResult<Self> {
        // SAFETY: no pointer arguments.
        handle(unsafe { syscall0(Syscall::EnvironmentCreate) }).map(Self)
    }
    pub fn current() -> HandleResult<Self> {
        // SAFETY: no pointer arguments; returns use-only authority.
        handle(unsafe { syscall0(Syscall::EnvironmentCurrent) }).map(Self)
    }
    pub fn as_handle(&self) -> &Handle {
        &self.0
    }
    fn raw(&self) -> usize {
        self.0.as_raw() as usize
    }
    pub fn set_root(&self, abi: &str, view: &VfsView) -> HandleResult<()> {
        let abi = cstring(abi)?;
        // SAFETY: the ABI string and both handles are live through the call.
        result(unsafe {
            syscall3(
                Syscall::EnvironmentSetRoot,
                self.raw(),
                abi.as_ptr() as usize,
                view.raw(),
            )
        })
        .map(|_| ())
    }
    pub fn remove_root(&self, abi: &str) -> HandleResult<()> {
        let abi = cstring(abi)?;
        // SAFETY: the ABI string is live through the call.
        result(unsafe {
            syscall2(
                Syscall::EnvironmentRemoveRoot,
                self.raw(),
                abi.as_ptr() as usize,
            )
        })
        .map(|_| ())
    }
    /// Give processes entering this Environment a network domain of their own,
    /// holding only loopback. Requires network management authority and an
    /// unsealed Environment.
    pub fn isolate_network(&self) -> HandleResult<()> {
        // SAFETY: no pointer arguments.
        result(unsafe { syscall1(Syscall::EnvironmentIsolateNetwork, self.raw()) }).map(|_| ())
    }
    /// Link the caller's network to this Environment's with a veth pair.
    ///
    /// `outer` is created in the caller's network and `inner` in the
    /// Environment's; neither is configured. Requires network management
    /// authority and an Environment with a network of its own.
    pub fn create_veth(&self, outer: &str, inner: &str) -> HandleResult<()> {
        let outer = cstring(outer)?;
        let inner = cstring(inner)?;
        // SAFETY: both names are live through the call.
        result(unsafe {
            syscall3(
                Syscall::EnvironmentCreateVeth,
                self.raw(),
                outer.as_ptr() as usize,
                inner.as_ptr() as usize,
            )
        })
        .map(|_| ())
    }
    /// Configure an interface in this Environment's own network, such as the
    /// inner end of a veth pair. Requires network management authority.
    pub fn configure_ipv4(
        &self,
        interface: &str,
        address: crate::network::Ipv4Address,
        netmask: crate::network::Ipv4Address,
        gateway: Option<crate::network::Ipv4Address>,
    ) -> HandleResult<()> {
        if interface.is_empty() {
            return Err(HandleError::InvalidParameter);
        }
        let request = scarlet_abi::RawNetworkConfigureIpv4Request {
            iface_ptr: interface.as_ptr() as usize,
            iface_len: interface.len(),
            address: address.0,
            netmask: netmask.0,
            gateway: gateway.map_or([0; 4], |gateway| gateway.0),
            // HAS_GATEWAY and MAKE_DEFAULT: the only link is the default.
            flags: if gateway.is_some() { 0b11 } else { 0b10 },
            metric: 0,
        };
        // SAFETY: the request and the interface name it points to stay
        // borrowed through the synchronous call.
        result(unsafe {
            syscall2(
                Syscall::EnvironmentConfigureIpv4,
                self.raw(),
                &request as *const scarlet_abi::RawNetworkConfigureIpv4Request as usize,
            )
        })
        .map(|_| ())
    }
    pub fn seal(&self) -> HandleResult<()> {
        // SAFETY: no pointer arguments.
        result(unsafe { syscall1(Syscall::EnvironmentSeal, self.raw()) }).map(|_| ())
    }
    pub fn root(&self, abi: &str) -> HandleResult<VfsView> {
        let abi = cstring(abi)?;
        // SAFETY: the ABI string is live; returned view has use-only authority.
        handle(unsafe {
            syscall2(
                Syscall::EnvironmentGetRoot,
                self.raw(),
                abi.as_ptr() as usize,
            )
        })
        .map(VfsView)
    }
    /// Spawn without inheriting ambient handles, including standard streams.
    pub fn spawn(
        &self,
        executable: &Handle,
        argv: &[&str],
        envp: &[&str],
        cwd: &str,
        handles: &[HandleMapping<'_>],
    ) -> HandleResult<u32> {
        self.spawn_with_options(
            executable,
            argv,
            envp,
            cwd,
            handles,
            SpawnOptions::default(),
        )
    }
    /// Spawn with explicit job-control placement and only the mapped handles.
    pub fn spawn_with_options(
        &self,
        executable: &Handle,
        argv: &[&str],
        envp: &[&str],
        cwd: &str,
        handles: &[HandleMapping<'_>],
        options: SpawnOptions<'_>,
    ) -> HandleResult<u32> {
        self.execute(
            Syscall::EnvironmentSpawn,
            executable,
            argv,
            envp,
            cwd,
            handles,
            options.abi,
            options.placement,
        )
        .map(|pid| pid as u32)
    }
    /// Replace this single-threaded process. On error its old image remains live.
    /// Only explicitly mapped handles survive; cwd is absolute in the target view.
    pub fn exec(
        &self,
        executable: &Handle,
        argv: &[&str],
        envp: &[&str],
        cwd: &str,
        handles: &[HandleMapping<'_>],
    ) -> HandleResult<Infallible> {
        self.execute(
            Syscall::EnvironmentExec,
            executable,
            argv,
            envp,
            cwd,
            handles,
            None,
            SpawnPlacement::Inherit,
        )?;
        Err(HandleError::SystemError(-1)) // a successful exec never resumes here
    }
    /// Explicit ABI selection for images without an unambiguous ABI marker.
    /// The selected ABI must still have a slot in this sealed Environment.
    pub fn exec_with_abi(
        &self,
        abi: &str,
        executable: &Handle,
        argv: &[&str],
        envp: &[&str],
        cwd: &str,
        handles: &[HandleMapping<'_>],
    ) -> HandleResult<Infallible> {
        self.execute(
            Syscall::EnvironmentExec,
            executable,
            argv,
            envp,
            cwd,
            handles,
            Some(abi),
            SpawnPlacement::Inherit,
        )?;
        Err(HandleError::SystemError(-1))
    }
    /// Spawn with an explicit ABI and only the mapped handles.
    pub fn spawn_with_abi(
        &self,
        abi: &str,
        executable: &Handle,
        argv: &[&str],
        envp: &[&str],
        cwd: &str,
        handles: &[HandleMapping<'_>],
    ) -> HandleResult<u32> {
        self.spawn_with_options(
            executable,
            argv,
            envp,
            cwd,
            handles,
            SpawnOptions {
                abi: Some(abi),
                placement: SpawnPlacement::Inherit,
            },
        )
    }
    fn execute(
        &self,
        syscall: Syscall,
        executable: &Handle,
        argv: &[&str],
        envp: &[&str],
        cwd: &str,
        handles: &[HandleMapping<'_>],
        abi: Option<&str>,
        placement: SpawnPlacement,
    ) -> HandleResult<usize> {
        if argv.len() > 256 || envp.len() > 256 || handles.len() > 1024 || !cwd.starts_with('/') {
            return Err(HandleError::InvalidParameter);
        }
        let argv: Vec<_> = argv
            .iter()
            .map(|s| cstring(s))
            .collect::<HandleResult<_>>()?;
        let envp: Vec<_> = envp
            .iter()
            .map(|s| cstring(s))
            .collect::<HandleResult<_>>()?;
        let mut argv_ptrs: Vec<_> = argv.iter().map(|s| s.as_ptr() as usize).collect();
        let mut envp_ptrs: Vec<_> = envp.iter().map(|s| s.as_ptr() as usize).collect();
        argv_ptrs.push(0);
        envp_ptrs.push(0);
        let cwd = cstring(cwd)?;
        let abi = abi.map(cstring).transpose()?;
        let handles: Vec<_> = handles
            .iter()
            .map(|h| RawEnvironmentHandleMapping {
                source: h.source.as_raw() as u32,
                target: h.target,
            })
            .collect();
        let raw = RawEnvironmentExec {
            size: core::mem::size_of::<RawEnvironmentExec>() as u32,
            flags: 0,
            argv: argv_ptrs.as_ptr() as usize,
            envp: envp_ptrs.as_ptr() as usize,
            cwd: cwd.as_ptr() as usize,
            handles: handles.as_ptr() as usize,
            handle_count: handles.len(),
        };
        let (tag, process_group) = placement.encode();
        let extended = RawEnvironmentSpawn {
            exec: RawEnvironmentExec {
                size: core::mem::size_of::<RawEnvironmentSpawn>() as u32,
                ..raw
            },
            placement: tag,
            process_group,
        };
        let options = if placement == SpawnPlacement::Inherit {
            &raw const raw as usize
        } else {
            &raw const extended as usize
        };
        // SAFETY: all records, arrays, C strings, and borrowed handles outlive
        // this synchronous call. The kernel copies inputs before replacing memory.
        result(unsafe {
            syscall4(
                syscall,
                self.raw(),
                executable.as_raw() as usize,
                options,
                abi.as_ref().map_or(0, |abi| abi.as_ptr() as usize),
            )
        })
    }
}
