use crate::sync::IrqRwSpinLock;
use alloc::{
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};

use crate::object::{KernelObject, KernelObjectRef, introspection};

pub mod syscall;

#[cfg(test)]
mod tests;

/// Handle type for referencing kernel objects
pub type Handle = u32;

/// Internal structure containing the actual handle table data.
/// This is wrapped in Arc<IrqRwSpinLock<...>> to enable sharing between tasks.
///
/// The slot vectors cover only the handles in use so far: creating, cloning
/// and closing a table cost what it holds, not [`HandleTable::MAX_HANDLES`].
/// Every empty slot below their length is either in `free_handles` or
/// reserved; every handle from their length up to the limit is free.
struct HandleTableInner {
    handles: Vec<Option<KernelObject>>,
    /// Metadata for each slot of `handles`.
    metadata: Vec<Option<HandleMetadata>>,
    /// Stack of the empty, unreserved slots below the vectors' length.
    free_handles: Vec<Handle>,
    /// Closing/recycling a shared descriptor invalidates poll subscriptions.
    removals: Arc<crate::sync::Waker>,
}

impl HandleTableInner {
    fn new() -> Self {
        Self {
            handles: Vec::new(),
            metadata: Vec::new(),
            free_handles: Vec::new(),
            removals: Arc::new(crate::sync::Waker::new_interruptible("handle-removal")),
        }
    }

    /// The slots in use, including unpublished reservations.
    fn used(&self) -> usize {
        self.handles.len() - self.free_handles.len()
    }

    /// Take an empty slot out of circulation: the most recently freed one,
    /// or the next one past the vectors.
    fn take_free(&mut self) -> Option<Handle> {
        if let Some(handle) = self.free_handles.pop() {
            return Some(handle);
        }
        self.extend_to(self.handles.len() + 1)?;
        Some((self.handles.len() - 1) as Handle)
    }

    /// Take the lowest empty slot out of circulation.
    fn take_lowest(&mut self) -> Option<Handle> {
        match self
            .free_handles
            .iter()
            .enumerate()
            .min_by_key(|(_, handle)| **handle)
            .map(|(index, _)| index)
        {
            Some(index) => Some(self.free_handles.swap_remove(index)),
            None => self.take_free(),
        }
    }

    /// Take `handle` out of circulation if it is an empty, unreserved slot.
    fn take_exact(&mut self, handle: Handle) -> bool {
        let index = handle as usize;
        if index >= HandleTable::MAX_HANDLES {
            return false;
        }
        if index >= self.handles.len() {
            let end = self.handles.len();
            if self.extend_to(index + 1).is_none() {
                return false;
            }
            // The slots skipped over are free, and the target is taken.
            self.free_handles
                .extend((end..index).map(|free| free as Handle));
            return true;
        }
        match self.free_handles.iter().position(|&free| free == handle) {
            Some(position) => {
                self.free_handles.swap_remove(position);
                true
            }
            None => false,
        }
    }

    /// Grow both slot vectors to `len` empty slots, within the limit.
    fn extend_to(&mut self, len: usize) -> Option<()> {
        if len > HandleTable::MAX_HANDLES {
            return None;
        }
        self.handles.resize_with(len, || None);
        self.metadata.resize_with(len, || None);
        Some(())
    }
}

/// Handle table for managing kernel objects with support for sharing between tasks.
///
/// This structure uses interior mutability via `Arc<IrqRwSpinLock<...>>` to enable
/// sharing between parent and child tasks when using CLONE_FILES flag.
/// The `Clone` implementation creates a shallow copy (Arc clone) that shares
/// the same underlying data. Use `deep_clone()` for an independent copy.
pub struct HandleTable {
    inner: Arc<IrqRwSpinLock<HandleTableInner>>,
}

/// Deferred cleanup may address a table without keeping every object in it
/// alive (including the object that owns the cleanup registration).
#[derive(Clone)]
pub(crate) struct WeakHandleTable(Weak<IrqRwSpinLock<HandleTableInner>>);
impl WeakHandleTable {
    pub(crate) fn upgrade(&self) -> Option<HandleTable> {
        self.0.upgrade().map(|inner| HandleTable { inner })
    }
}

/// An unpublished descriptor slot reserved before an operation with filesystem
/// side effects. Other threads sharing the table cannot allocate this slot.
/// Dropping the reservation on any error restores the slot automatically.
pub struct HandleReservation<'a> {
    table: &'a HandleTable,
    handle: Option<Handle>,
}

impl HandleReservation<'_> {
    pub fn install(mut self, mut object: KernelObject, metadata: HandleMetadata) -> Handle {
        object.ensure_handle_ownership();
        let handle = self.handle.take().expect("live handle reservation");
        let mut inner = self.table.inner.write();
        debug_assert!(inner.handles[handle as usize].is_none());
        debug_assert!(!inner.free_handles.contains(&handle));
        inner.handles[handle as usize] = Some(object);
        inner.metadata[handle as usize] = Some(metadata);
        handle
    }
}

impl Drop for HandleReservation<'_> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.table.inner.write().free_handles.push(handle);
        }
    }
}

impl HandleTable {
    pub(crate) fn downgrade(&self) -> WeakHandleTable {
        WeakHandleTable(Arc::downgrade(&self.inner))
    }
    /// Bounded kernel-object namespace shared by files, GPU resources and
    /// completion notifications. This is not a POSIX descriptor-set size.
    pub const MAX_HANDLES: usize = 16_384;

    /// Create a new empty handle table.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(IrqRwSpinLock::new(HandleTableInner::new())),
        }
    }

    /// Create a deep clone of this handle table (independent copy).
    ///
    /// This method creates a completely independent copy of the handle table,
    /// including all handles and metadata. Use this when you need separate
    /// handle tables for parent and child tasks (non-CLONE_FILES behavior).
    pub fn deep_clone(&self) -> Self {
        let mut clone = HandleTableInner::new();
        {
            // Logical duplication must precede a concurrent last close of the
            // source descriptor, so retain the snapshot lock here. An Arc-only
            // snapshot followed by cloning outside this lock could expose a
            // spurious pipe EOF or socket disconnect.
            let inner = self.inner.read();
            clone.handles = inner.handles.clone();
            clone.metadata = inner.metadata.clone();
            clone.free_handles = inner.free_handles.clone();
            // Reservations belong only to the source table: their slots are
            // free in the copy. Keep the free stack's order, and find them in
            // one pass rather than a contains() scan per slot.
            let mut listed = vec![false; inner.handles.len()];
            for &handle in &inner.free_handles {
                listed[handle as usize] = true;
            }
            for (index, slot) in inner.handles.iter().enumerate() {
                if slot.is_none() && !listed[index] {
                    clone.free_handles.push(index as Handle);
                }
            }
        }
        Self {
            inner: Arc::new(IrqRwSpinLock::new(clone)),
        }
    }

    /// O(1) allocation with automatic metadata inference
    pub fn insert(&self, obj: KernelObject) -> Result<Handle, &'static str> {
        let metadata = Self::infer_metadata_from_object(&obj);
        self.insert_with_metadata(obj, metadata)
    }

    /// O(1) allocation with explicit metadata
    pub fn insert_with_metadata(
        &self,
        mut obj: KernelObject,
        metadata: HandleMetadata,
    ) -> Result<Handle, &'static str> {
        obj.ensure_handle_ownership();
        let mut inner = self.inner.write();
        if let Some(handle) = inner.take_free() {
            inner.handles[handle as usize] = Some(obj);
            inner.metadata[handle as usize] = Some(metadata);
            Ok(handle)
        } else {
            Err("Too many open KernelObjects, limit reached")
        }
    }

    /// Atomically reserve the lowest unused slot without holding the table
    /// lock across VFS operations, which may block. The slot is invisible to
    /// get/close and unavailable to all allocators until installed or dropped.
    pub fn reserve_lowest(&self) -> Result<HandleReservation<'_>, &'static str> {
        let mut inner = self.inner.write();
        let handle = inner
            .take_lowest()
            .ok_or("Too many open KernelObjects, limit reached")?;
        Ok(HandleReservation {
            table: self,
            handle: Some(handle),
        })
    }

    /// Allocate the lowest available descriptor for C/POSIX adapters. Legacy
    /// handle insertion retains its O(1) free-stack allocation policy.
    pub fn insert_lowest_with_metadata(
        &self,
        obj: KernelObject,
        metadata: HandleMetadata,
    ) -> Result<Handle, &'static str> {
        Ok(self.reserve_lowest()?.install(obj, metadata))
    }

    /// Infer metadata from KernelObject type and usage context
    ///
    /// This function provides reasonable defaults for handle roles based on the KernelObject type.
    /// Applications can override this by using insert_with_metadata() to specify exact roles.
    fn infer_metadata_from_object(object: &KernelObject) -> HandleMetadata {
        let handle_type = match object {
            KernelObject::Pipe(_) => {
                // Pipes are typically used for IPC, but could also be used for
                // logging, temp storage, etc. We default to IPC as the most common case.
                HandleType::IpcChannel
            }
            KernelObject::File(_file_obj) => {
                // Files can serve many roles. Without additional context,
                // we default to Regular usage. Applications should use
                // insert_with_metadata() to specify specific roles like
                // ConfigFile, LogOutput, etc.
                HandleType::Regular
            }
            #[cfg(feature = "network")]
            KernelObject::Socket(_) => {
                // Sockets are used for network and IPC communication
                HandleType::IpcChannel
            }
            KernelObject::EventChannel(_) => {
                // Event channels are used for pub/sub communication
                HandleType::EventChannel
            }
            KernelObject::EventSubscription(_) => {
                // Event subscriptions are used for receiving events
                HandleType::EventSubscription
            }
            KernelObject::SharedMemory(_) => {
                // Shared memory is used for IPC and data sharing
                HandleType::IpcChannel
            }
            KernelObject::Counter(_) => {
                // Counter is used for event notification (IPC)
                HandleType::IpcChannel
            }
            KernelObject::Timer(_) => HandleType::IpcChannel,
            KernelObject::ResourceGroup(_)
            | KernelObject::ProcessScope(_)
            | KernelObject::MountNamespace(_)
            | KernelObject::ShieldPolicy(_)
            | KernelObject::ShieldPolicyFactory(_)
            | KernelObject::Environment(_)
            | KernelObject::VfsView(_) => HandleType::Regular,
            #[cfg(feature = "gpu")]
            KernelObject::Gpu(_) => HandleType::Regular,
            #[cfg(address_spaces)]
            KernelObject::AddressSpace(_) => HandleType::Regular,
            #[cfg(feature = "hypervisor")]
            KernelObject::HypervisorVm(_) => HandleType::Regular,
            #[cfg(feature = "hypervisor")]
            KernelObject::HypervisorVcpu(_) => HandleType::Regular,
        };

        HandleMetadata {
            handle_type,
            access_mode: AccessMode::ReadWrite, // Default value
            special_semantics: None,            // Normal behavior (inherit on exec, etc.)
        }
    }

    /// O(1) access - executes a closure with a reference to the KernelObject
    ///
    /// Since the internal data is protected by an IRQ reader-writer spin lock, we cannot return a direct
    /// reference. Instead, use this method to access the object within a closure.
    pub fn with_object<F, R>(&self, handle: Handle, f: F) -> Option<R>
    where
        F: FnOnce(&KernelObject) -> R,
    {
        if handle as usize >= Self::MAX_HANDLES {
            return None;
        }
        let inner = self.inner.read();
        inner
            .handles
            .get(handle as usize)
            .and_then(Option::as_ref)
            .map(f)
    }

    /// O(1) access that keeps the object alive independently of the table slot.
    ///
    /// The returned wrapper contains an Arc-level clone of the object. Closing
    /// or replacing the handle from another task sharing this table therefore
    /// cannot invalidate an operation already in progress. This is not dup
    /// semantics and does not invoke custom clone hooks.
    ///
    /// # Arguments
    ///
    /// * `handle` - Handle number to access
    ///
    /// # Returns
    ///
    /// Arc-level object clone if the handle exists, otherwise `None`.
    pub fn get(&self, handle: Handle) -> Option<KernelObject> {
        if handle as usize >= Self::MAX_HANDLES {
            return None;
        }
        let inner = self.inner.read();
        inner
            .handles
            .get(handle as usize)
            .and_then(Option::as_ref)
            .map(KernelObject::arc_clone)
    }

    /// O(1) borrowed access that hides `Arc` ownership from the caller.
    ///
    /// Since the internal data is protected by an IRQ reader-writer spin lock, the borrowed view is
    /// available only for the duration of the closure. Use this for ordinary
    /// handle operations that should not extend object lifetime beyond the
    /// owning handle table.
    ///
    /// # Arguments
    ///
    /// * `handle` - Handle number to access
    /// * `f` - Closure executed with a borrowed kernel object view
    ///
    /// # Returns
    ///
    /// The closure result if the handle exists, otherwise `None`.
    pub fn with_object_ref<F, R>(&self, handle: Handle, f: F) -> Option<R>
    where
        F: for<'a> FnOnce(KernelObjectRef<'a>) -> R,
    {
        if handle as usize >= Self::MAX_HANDLES {
            return None;
        }
        let inner = self.inner.read();
        inner
            .handles
            .get(handle as usize)
            .and_then(Option::as_ref)
            .map(|object| f(KernelObjectRef::new(object)))
    }

    /// O(1) access - returns an Arc-level clone of the KernelObject if it exists.
    ///
    /// This method returns an Arc-level clone of the KernelObject. Unlike the Clone
    /// trait which may have side effects (e.g., incrementing Pipe reader/writer counts),
    /// this performs a simple Arc reference count increment without modifying object state.
    ///
    /// This is an explicit-name alias for [`HandleTable::get`].
    pub fn get_arc_clone(&self, handle: Handle) -> Option<KernelObject> {
        self.get(handle)
    }

    /// Return Arc-level clones of a handle's object and metadata from one table snapshot.
    ///
    /// The object and metadata are read while holding the same inner read lock, so the
    /// returned pair always describes the same handle-table slot state.
    ///
    /// # Arguments
    ///
    /// * `handle` - Handle number to access.
    ///
    /// # Returns
    ///
    /// An Arc-level object clone and metadata clone when both exist for `handle`, otherwise
    /// `None`.
    pub fn get_arc_clone_with_metadata(
        &self,
        handle: Handle,
    ) -> Option<(KernelObject, HandleMetadata)> {
        if handle as usize >= Self::MAX_HANDLES {
            return None;
        }
        let inner = self.inner.read();
        let object = inner
            .handles
            .get(handle as usize)
            .and_then(Option::as_ref)?;
        let metadata = inner
            .metadata
            .get(handle as usize)
            .and_then(Option::as_ref)?;
        Some((object.arc_clone(), metadata.clone()))
    }

    /// O(1) access - returns a full clone and metadata with dup() semantics.
    ///
    /// This method uses the KernelObject's Clone trait which may invoke custom_clone()
    /// for objects like Pipes. The object and metadata are cloned under the same read
    /// lock so duplication cannot widen or otherwise reconstruct handle-scoped rights.
    ///
    /// # Arguments
    ///
    /// * `handle` - Handle number to duplicate.
    ///
    /// # Returns
    ///
    /// The duplicated object and exact handle metadata when the handle exists,
    /// otherwise `None`.
    pub fn clone_for_dup(&self, handle: Handle) -> Option<(KernelObject, HandleMetadata)> {
        if handle as usize >= Self::MAX_HANDLES {
            return None;
        }
        let inner = self.inner.read();
        let object = inner
            .handles
            .get(handle as usize)
            .and_then(Option::as_ref)?;
        let metadata = inner
            .metadata
            .get(handle as usize)
            .and_then(Option::as_ref)?;
        Some((object.clone(), metadata.clone()))
    }

    /// O(1) removal
    pub fn remove(&self, handle: Handle) -> Option<KernelObject> {
        if handle as usize >= Self::MAX_HANDLES {
            return None;
        }

        let mut inner = self.inner.write();
        let object = inner.handles.get_mut(handle as usize)?.take()?;
        inner.metadata[handle as usize] = None;
        inner.free_handles.push(handle);
        let removals = Arc::clone(&inner.removals);
        drop(inner);
        removals.wake_all();
        Some(object)
    }

    /// Subscribe before resolving watched handles, then recheck generation
    /// after wait registration to catch close/reuse through CLONE_FILES.
    pub(crate) fn subscribe_removals(
        &self,
        waiter: &Arc<crate::sync::Waker>,
    ) -> crate::sync::ReadinessRegistration {
        let source = Arc::clone(&self.inner.read().removals);
        source.subscribe_readiness(waiter)
    }

    /// Update metadata for an existing handle
    pub fn update_metadata(
        &self,
        handle: Handle,
        new_metadata: HandleMetadata,
    ) -> Result<(), &'static str> {
        if handle as usize >= Self::MAX_HANDLES {
            return Err("Invalid handle");
        }

        let mut inner = self.inner.write();
        if inner
            .handles
            .get(handle as usize)
            .is_some_and(Option::is_some)
        {
            inner.metadata[handle as usize] = Some(new_metadata);
            Ok(())
        } else {
            Err("Handle does not exist")
        }
    }

    /// Get the number of occupied slots, including unpublished reservations.
    pub fn open_count(&self) -> usize {
        let inner = self.inner.read();
        inner.used()
    }

    /// Get all active handles
    pub fn active_handles(&self) -> Vec<Handle> {
        let inner = self.inner.read();
        inner
            .handles
            .iter()
            .enumerate()
            .filter_map(|(i, handle)| {
                if handle.is_some() {
                    Some(i as Handle)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Check if this is the sole owner of the underlying handle table.
    ///
    /// Returns `true` if no other `HandleTable` shares the same inner data
    /// (i.e., the `Arc` strong reference count is 1).
    /// This is used to decide whether `close_all` should run during task exit:
    /// when the handle table is shared via `CLONE_FILES` (threads), only the
    /// last task holding the table should close all handles.
    pub fn is_sole_owner(&self) -> bool {
        Arc::strong_count(&self.inner) == 1
    }

    pub(crate) fn exchange_exec_table(&self, other: &Self) {
        assert!(self.is_sole_owner() && other.is_sole_owner());
        core::mem::swap(&mut *self.inner.write(), &mut *other.inner.write());
    }

    /// Install an explicitly mapped handle into an unpublished exec table.
    pub(crate) fn insert_exec_handle(
        &self,
        handle: Handle,
        mut object: KernelObject,
        metadata: HandleMetadata,
    ) -> Result<(), &'static str> {
        if handle as usize >= Self::MAX_HANDLES {
            return Err("invalid target handle");
        }
        object.ensure_handle_ownership();
        let mut inner = self.inner.write();
        if !inner.take_exact(handle) {
            return Err("duplicate or reserved target handle");
        }
        inner.handles[handle as usize] = Some(object);
        inner.metadata[handle as usize] = Some(metadata);
        Ok(())
    }

    pub(crate) fn remove_close_on_exec(&self) {
        for handle in self.active_handles() {
            if self.get_metadata(handle).is_some_and(|metadata| {
                matches!(
                    metadata.special_semantics,
                    Some(SpecialSemantics::CloseOnExec)
                )
            }) {
                drop(self.remove(handle));
            }
        }
    }

    /// Close all handles (for process termination)
    pub fn close_all(&self) {
        // Some kernel objects perform synchronous teardown from `Drop`. Detach
        // every object while holding the table lock, then run those destructors
        // after the lock (and its IRQ/preemption guard) has been released.
        let mut removed_objects = Vec::new();
        let removals;
        {
            let mut inner = self.inner.write();
            removals = Arc::clone(&inner.removals);
            for i in 0..inner.handles.len() {
                if let Some(obj) = inner.handles[i].take() {
                    inner.metadata[i] = None; // Clear metadata too
                    inner.free_handles.push(i as Handle);
                    removed_objects.push(obj);
                }
            }
        }
        if !removed_objects.is_empty() {
            removals.wake_all();
        }
        drop(removed_objects);
    }

    /// Check if a handle is valid
    pub fn is_valid_handle(&self, handle: Handle) -> bool {
        if handle as usize >= Self::MAX_HANDLES {
            return false;
        }
        let inner = self.inner.read();
        inner
            .handles
            .get(handle as usize)
            .is_some_and(Option::is_some)
    }

    /// Get metadata for a handle - returns a clone since we can't return a reference
    pub fn get_metadata(&self, handle: Handle) -> Option<HandleMetadata> {
        if handle as usize >= Self::MAX_HANDLES {
            return None;
        }
        let inner = self.inner.read();
        inner.metadata.get(handle as usize).cloned().flatten()
    }

    /// Set close-on-exec while holding the same lock that protects descriptor
    /// removal/reuse. Do not fetch and replace metadata through separate locks.
    pub fn set_close_on_exec(&self, handle: Handle, enabled: bool) -> Result<(), &'static str> {
        if handle as usize >= Self::MAX_HANDLES {
            return Err("Invalid handle");
        }
        let mut inner = self.inner.write();
        let metadata = inner
            .metadata
            .get_mut(handle as usize)
            .and_then(Option::as_mut)
            .ok_or("Invalid handle")?;
        if enabled {
            if metadata.special_semantics.is_some()
                && metadata.special_semantics != Some(SpecialSemantics::CloseOnExec)
            {
                // The legacy metadata model cannot store two special semantics.
                return Err("Conflicting special semantics");
            }
            metadata.special_semantics = Some(SpecialSemantics::CloseOnExec);
        } else if metadata.special_semantics == Some(SpecialSemantics::CloseOnExec) {
            metadata.special_semantics = None;
        }
        Ok(())
    }

    /// Execute a closure with access to metadata
    pub fn with_metadata<F, R>(&self, handle: Handle, f: F) -> Option<R>
    where
        F: FnOnce(&HandleMetadata) -> R,
    {
        if handle as usize >= Self::MAX_HANDLES {
            return None;
        }
        let inner = self.inner.read();
        inner
            .metadata
            .get(handle as usize)
            .and_then(Option::as_ref)
            .map(f)
    }

    /// Iterate over handles with their objects and metadata, executing a closure for each
    pub fn for_each_with_metadata<F>(&self, mut f: F)
    where
        F: FnMut(Handle, &KernelObject, &HandleMetadata),
    {
        let inner = self.inner.read();
        for (i, obj) in inner.handles.iter().enumerate() {
            if let Some(o) = obj.as_ref() {
                if let Some(m) = inner.metadata[i].as_ref() {
                    f(i as Handle, o, m);
                }
            }
        }
    }

    /// Get detailed information about a KernelObject for user space introspection
    pub fn get_object_info(&self, handle: Handle) -> Option<introspection::KernelObjectInfo> {
        let inner = self.inner.read();

        if handle as usize >= Self::MAX_HANDLES {
            return None;
        }

        let kernel_obj = inner
            .handles
            .get(handle as usize)
            .and_then(Option::as_ref)?;
        let metadata = inner
            .metadata
            .get(handle as usize)
            .and_then(Option::as_ref)?;
        let handle_role = introspection::HandleRole::from(metadata.handle_type.clone());
        let (readable, writable) = metadata.access_mode.into();

        match kernel_obj {
            KernelObject::MountNamespace(_) => {
                let mut info = introspection::KernelObjectInfo::for_environment(false, false);
                info.object_type = introspection::KernelObjectType::MountNamespace;
                Some(info)
            }
            KernelObject::ResourceGroup(_) => {
                let mut info = introspection::KernelObjectInfo::for_environment(false, true);
                info.object_type = introspection::KernelObjectType::ResourceGroup;
                Some(info)
            }
            KernelObject::ProcessScope(_) => {
                let mut info = introspection::KernelObjectInfo::for_environment(false, true);
                info.object_type = introspection::KernelObjectType::ProcessScope;
                Some(info)
            }
            KernelObject::ShieldPolicy(cap) => {
                let mut info =
                    introspection::KernelObjectInfo::for_environment(false, cap.administer);
                info.object_type = introspection::KernelObjectType::ShieldPolicy;
                Some(info)
            }
            KernelObject::ShieldPolicyFactory(_) => {
                let mut info = introspection::KernelObjectInfo::for_environment(false, true);
                info.object_type = introspection::KernelObjectType::ShieldPolicyFactory;
                Some(info)
            }
            KernelObject::Environment(cap) => Some(
                introspection::KernelObjectInfo::for_environment(false, cap.writable),
            ),
            KernelObject::VfsView(cap) => Some(introspection::KernelObjectInfo::for_environment(
                true,
                cap.writable,
            )),
            KernelObject::File(_) => Some(introspection::KernelObjectInfo::for_file(
                handle_role,
                readable,
                writable,
            )),
            KernelObject::Pipe(_) => Some(introspection::KernelObjectInfo::for_pipe(
                handle_role,
                readable,
                writable,
            )),
            #[cfg(feature = "network")]
            KernelObject::Socket(_) => Some(introspection::KernelObjectInfo::for_socket(
                handle_role,
                readable,
                writable,
            )),
            KernelObject::EventChannel(_) => Some(
                introspection::KernelObjectInfo::for_event_channel(handle_role),
            ),
            KernelObject::EventSubscription(_) => Some(
                introspection::KernelObjectInfo::for_event_subscription(handle_role),
            ),
            KernelObject::SharedMemory(_) => Some(
                introspection::KernelObjectInfo::for_shared_memory(handle_role, readable, writable),
            ),
            KernelObject::Counter(_) => Some(introspection::KernelObjectInfo::for_counter(
                handle_role,
                readable,
                writable,
            )),
            KernelObject::Timer(_) => Some(introspection::KernelObjectInfo::for_timer(
                handle_role,
                readable,
                writable,
            )),
            #[cfg(feature = "gpu")]
            KernelObject::Gpu(gpu) => Some(introspection::KernelObjectInfo::for_gpu(
                handle_role,
                readable,
                writable,
                gpu.as_memory_mappable().is_some(),
                gpu.as_selectable().is_some(),
                gpu.as_control_ops().is_some(),
            )),
            #[cfg(address_spaces)]
            KernelObject::AddressSpace(_) => None,
            #[cfg(feature = "hypervisor")]
            KernelObject::HypervisorVm(_) => None,
            #[cfg(feature = "hypervisor")]
            KernelObject::HypervisorVcpu(_) => None,
        }
    }

    /// Get access to the free_handles vector length for testing purposes
    #[cfg(test)]
    pub fn free_handles_len(&self) -> usize {
        Self::MAX_HANDLES - self.inner.read().used()
    }
}

impl Default for HandleTable {
    fn default() -> Self {
        Self::new()
    }
}

/// Handle metadata for managing special semantics and ABI conversion
///
/// This metadata describes HOW a handle is being used, not WHAT the underlying KernelObject is.
/// This enables proper ABI conversion, security policies, and resource management.
///
/// ## Examples of Role-based Usage
///
/// ```rust
/// // Same file object used in different roles
/// let config_file = file_obj.clone();
/// let log_file = file_obj.clone();
///
/// // Handle for reading configuration
/// let config_handle = task.handle_table.insert_with_metadata(
///     KernelObject::File(config_file),
///     HandleMetadata {
///         handle_type: HandleType::ConfigFile,
///         access_mode: AccessMode::ReadOnly,
///         special_semantics: Some(SpecialSemantics::CloseOnExec),
///     }
/// )?;
///
/// // Handle for writing logs
/// let log_handle = task.handle_table.insert_with_metadata(
///     KernelObject::File(log_file),
///     HandleMetadata {
///         handle_type: HandleType::LogOutput,
///         access_mode: AccessMode::WriteOnly,
///         special_semantics: Some(SpecialSemantics::Append),
///     }
/// )?;
/// ```
///
/// Clone implementation creates a shallow copy (Arc clone).
/// This means the cloned HandleTable shares the same underlying data.
/// Use `deep_clone()` to create an independent copy.
impl Clone for HandleTable {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

#[derive(Clone, Debug)]
pub struct HandleMetadata {
    pub handle_type: HandleType,
    pub access_mode: AccessMode,
    pub special_semantics: Option<SpecialSemantics>,
}

/// Role-based handle classification
///
/// This enum describes HOW a handle is being used, not WHAT the underlying KernelObject is.
/// The same KernelObject (e.g., a File) could be used in different roles by different handles.
#[derive(Clone, Debug, PartialEq)]
pub enum HandleType {
    /// Standard input/output/error streams
    StandardInputOutput(StandardInputOutput),
    /// Inter-process communication channel
    IpcChannel,
    /// Event channel for pub/sub communication
    EventChannel,
    /// Event subscription for receiving events
    EventSubscription,
    /// Default/generic usage
    Regular,
}

#[derive(Clone, Debug, PartialEq)]
pub enum StandardInputOutput {
    Stdin,
    Stdout,
    Stderr,
}

#[derive(Clone, Debug, PartialEq, Copy)]
pub enum AccessMode {
    ReadOnly,
    WriteOnly,
    ReadWrite,
}

/// Special behaviors that differ from default Unix semantics
#[derive(Clone, Debug, PartialEq)]
pub enum SpecialSemantics {
    CloseOnExec, // Close on exec (O_CLOEXEC)
    NonBlocking, // Non-blocking mode (O_NONBLOCK)
    Append,      // Append mode (O_APPEND)
    Sync,        // Synchronous writes (O_SYNC)
}

impl Default for HandleMetadata {
    fn default() -> Self {
        Self {
            handle_type: HandleType::Regular,
            access_mode: AccessMode::ReadWrite,
            special_semantics: None,
        }
    }
}
