//! Versioned label policies and explicit subject assignment, independent of
//! Environment, filesystem views and namespaces. Enforcement points choose
//! their numeric classes and permission masks.
extern crate alloc;
use crate::{
    Handle,
    handle::{HandleError, HandleResult, introspection::KernelObjectType},
};
use alloc::vec::Vec;
pub use scarlet_abi::shield::{
    MAX_LABEL_BYTES, MAX_LABEL_SETS, MAX_LABELS, MAX_RULES, MAX_SET_MEMBERS,
};
pub use scarlet_abi::shield::{
    RawExecTransition as ExecTransition, RawFileCreate as FileCreate,
    RawFileRelabel as FileRelabel, RawRule as Rule, RawTransition as Transition,
};
use scarlet_abi::shield::{RawLabel, RawRule};
pub use scarlet_abi::shield::{
    RawLabelSelector as LabelSelector, RawLabelSet as LabelSet,
    RawPrincipalRangeTransition as PrincipalRangeTransition, RawSetFileRule as SetFileRule,
    RawSetGrant as SetGrant, RawSetMember as SetMember,
};
use scarlet_sys::{Syscall, syscall0, syscall1, syscall2, syscall4, syscall5, syscall6};

#[derive(Default)]
pub struct LabelSetUpdate<'a> {
    pub sets: &'a [LabelSet],
    pub members: &'a [SetMember],
    pub grants: &'a [SetGrant],
    pub files: &'a [SetFileRule],
}

/// Transferable authority to construct new policies without carrying an
/// existing policy's management handle. Acquired handles are close-on-exec.
pub struct PolicyFactory(Handle);
impl PolicyFactory {
    /// Retain the caller's existing construction authority. This cannot grant
    /// authority to an ordinary process that does not already possess it.
    pub fn acquire() -> HandleResult<Self> {
        // SAFETY: no pointer arguments; the kernel checks construction authority.
        let result = unsafe { syscall0(Syscall::ShieldPolicyFactory) };
        if result == usize::MAX {
            return Err(HandleError::InvalidParameter);
        }
        // SAFETY: a successful syscall transfers ownership of a new handle.
        Self::from_handle(unsafe { Handle::from_raw(result as i32) }?)
    }

    pub fn from_handle(handle: Handle) -> HandleResult<Self> {
        if handle.object_info().object_type != KernelObjectType::ShieldPolicyFactory {
            return Err(HandleError::InvalidParameter);
        }
        Ok(Self(handle))
    }

    pub fn as_handle(&self) -> &Handle {
        &self.0
    }
}

pub struct Policy(Handle);
impl Policy {
    pub fn generation(&self) -> HandleResult<u64> {
        let mut generation = 0u64;
        // SAFETY: the output lives through the synchronous copy.
        let result = unsafe {
            syscall2(
                Syscall::ShieldPolicyGeneration,
                self.0.as_raw() as usize,
                &mut generation as *mut u64 as usize,
            )
        };
        if result == 0 {
            Ok(generation)
        } else {
            Err(HandleError::InvalidParameter)
        }
    }
    /// Requires the management capability. A subject's current-policy handle
    /// cannot publish updates. All borrowed records live through the copy.
    pub fn extend(
        &self,
        expected_generation: u64,
        labels: &[(u32, &str)],
        rules: &[Rule],
        transitions: &[Transition],
        exec: &[ExecTransition],
        create: &[FileCreate],
        relabel: &[FileRelabel],
    ) -> HandleResult<()> {
        self.extend_with_sets(
            expected_generation,
            labels,
            rules,
            transitions,
            exec,
            create,
            relabel,
            LabelSetUpdate::default(),
        )
    }

    /// Atomically add label sets, memberships and shared rules along with an
    /// ordinary update. Set identifiers are scoped to this policy capability.
    pub fn extend_with_sets(
        &self,
        expected_generation: u64,
        labels: &[(u32, &str)],
        rules: &[Rule],
        transitions: &[Transition],
        exec: &[ExecTransition],
        create: &[FileCreate],
        relabel: &[FileRelabel],
        sets: LabelSetUpdate<'_>,
    ) -> HandleResult<()> {
        self.extend_with_principal_ranges(
            expected_generation,
            labels,
            rules,
            transitions,
            exec,
            create,
            relabel,
            sets,
            &[],
        )
    }

    /// Publish principal intervals and their labels/grants in one generation.
    /// The existing management capability remains required by the kernel.
    pub fn extend_with_principal_ranges(
        &self,
        expected_generation: u64,
        labels: &[(u32, &str)],
        rules: &[Rule],
        transitions: &[Transition],
        exec: &[ExecTransition],
        create: &[FileCreate],
        relabel: &[FileRelabel],
        sets: LabelSetUpdate<'_>,
        principal_ranges: &[PrincipalRangeTransition],
    ) -> HandleResult<()> {
        if principal_ranges.len() > MAX_RULES
            || principal_ranges.iter().any(|rule| rule.first > rule.last)
        {
            return Err(HandleError::InvalidParameter);
        }
        if sets.sets.len() > scarlet_abi::shield::MAX_LABEL_SETS
            || sets.members.len() > scarlet_abi::shield::MAX_SET_MEMBERS
            || sets.grants.len() > MAX_RULES
            || sets.files.len() > MAX_RULES
        {
            return Err(HandleError::InvalidParameter);
        }
        if labels.len() > MAX_LABELS
            || labels
                .iter()
                .any(|(_, name)| name.is_empty() || name.len() > MAX_LABEL_BYTES)
            || [
                rules.len(),
                transitions.len(),
                exec.len(),
                create.len(),
                relabel.len(),
            ]
            .iter()
            .any(|count| *count > MAX_RULES)
        {
            return Err(HandleError::InvalidParameter);
        }
        let labels: Vec<_> = labels
            .iter()
            .map(|(id, name)| RawLabel {
                id: *id,
                name_len: name.len() as u32,
                name: name.as_ptr() as u64,
            })
            .collect();
        let has_sets = !sets.sets.is_empty()
            || !sets.members.is_empty()
            || !sets.grants.is_empty()
            || !sets.files.is_empty();
        let raw = scarlet_abi::shield::RawPolicyUpdate {
            version: if !principal_ranges.is_empty() {
                scarlet_abi::shield::POLICY_UPDATE_PRINCIPAL_RANGES_VERSION
            } else if has_sets {
                scarlet_abi::shield::POLICY_UPDATE_SETS_VERSION
            } else {
                scarlet_abi::shield::POLICY_UPDATE_VERSION
            },
            expected_generation,
            labels: labels.as_ptr() as u64,
            label_count: labels.len() as u64,
            rules: rules.as_ptr() as u64,
            rule_count: rules.len() as u64,
            transitions: transitions.as_ptr() as u64,
            transition_count: transitions.len() as u64,
            exec_transitions: exec.as_ptr() as u64,
            exec_transition_count: exec.len() as u64,
            file_create: create.as_ptr() as u64,
            file_create_count: create.len() as u64,
            file_relabel: relabel.as_ptr() as u64,
            file_relabel_count: relabel.len() as u64,
            ..Default::default()
        };
        let extended = scarlet_abi::shield::RawPolicyUpdateWithSets {
            base: raw,
            sets: sets.sets.as_ptr() as u64,
            set_count: sets.sets.len() as u64,
            members: sets.members.as_ptr() as u64,
            member_count: sets.members.len() as u64,
            set_grants: sets.grants.as_ptr() as u64,
            set_grant_count: sets.grants.len() as u64,
            set_files: sets.files.as_ptr() as u64,
            set_file_count: sets.files.len() as u64,
            reserved: [0; 2],
        };
        let ranged = scarlet_abi::shield::RawPolicyUpdateWithPrincipalRanges {
            base: extended,
            principal_ranges: principal_ranges.as_ptr() as u64,
            principal_range_count: principal_ranges.len() as u64,
        };
        // SAFETY: the specification, records and names are borrowed until return.
        let result = unsafe {
            scarlet_sys::syscall3(
                Syscall::ShieldPolicyExtend,
                self.0.as_raw() as usize,
                &ranged as *const _ as usize,
                if !principal_ranges.is_empty() {
                    224
                } else if has_sets {
                    208
                } else {
                    128
                },
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(HandleError::InvalidParameter)
        }
    }

    /// Requires a policy factory, bootstrap authority, or an existing policy
    /// management handle. The newly created policy has independent identity.
    pub fn create(labels: &[(u32, &str)], rules: &[RawRule]) -> HandleResult<Self> {
        let raw: Vec<_> = labels
            .iter()
            .map(|(id, name)| RawLabel {
                id: *id,
                name_len: name.len() as u32,
                name: name.as_ptr() as u64,
            })
            .collect();
        if labels.iter().any(|(_, name)| name.len() > 255) {
            return Err(HandleError::InvalidParameter);
        }
        // SAFETY: all arrays and borrowed names live through this synchronous copy.
        let result = unsafe {
            syscall4(
                Syscall::ShieldPolicyCreate,
                raw.as_ptr() as usize,
                raw.len(),
                rules.as_ptr() as usize,
                rules.len(),
            )
        };
        Self::returned(result)
    }
    /// Create immutable, explicitly delegated transitions without giving child
    /// processes the management capability. Principal conditions are checked
    /// against all three native identity slots when a transition is requested.
    pub fn create_with_transitions(
        labels: &[(u32, &str)],
        rules: &[RawRule],
        transitions: &[Transition],
    ) -> HandleResult<Self> {
        if labels.iter().any(|(_, name)| name.len() > 255) {
            return Err(HandleError::InvalidParameter);
        }
        let raw: Vec<_> = labels
            .iter()
            .map(|(id, name)| RawLabel {
                id: *id,
                name_len: name.len() as u32,
                name: name.as_ptr() as u64,
            })
            .collect();
        // SAFETY: all borrowed arrays live through this synchronous kernel copy.
        Self::returned(unsafe {
            syscall6(
                Syscall::ShieldPolicyCreateWithTransitions,
                raw.as_ptr() as usize,
                raw.len(),
                rules.as_ptr() as usize,
                rules.len(),
                transitions.as_ptr() as usize,
                transitions.len(),
            )
        })
    }
    /// Create file-dependent exec rules without delegating direct set-label authority.
    pub fn create_with_exec_transitions(
        labels: &[(u32, &str)],
        rules: &[Rule],
        transitions: &[Transition],
        exec: &[ExecTransition],
    ) -> HandleResult<Self> {
        if labels.iter().any(|(_, name)| name.len() > 255) {
            return Err(HandleError::InvalidParameter);
        }
        let raw: Vec<_> = labels
            .iter()
            .map(|(id, name)| RawLabel {
                id: *id,
                name_len: name.len() as u32,
                name: name.as_ptr() as u64,
            })
            .collect();
        let spec = [
            raw.as_ptr() as u64,
            raw.len() as u64,
            rules.as_ptr() as u64,
            rules.len() as u64,
            transitions.as_ptr() as u64,
            transitions.len() as u64,
            exec.as_ptr() as u64,
            exec.len() as u64,
        ];
        // SAFETY: fixed-width specification and all borrowed arrays live through the copy.
        Self::returned(unsafe {
            syscall2(Syscall::ShieldPolicyCreateExec, spec.as_ptr() as usize, 64)
        })
    }
    /// Derive a fresh immutable policy before binding administrator-pinned files.
    pub fn with_file_rules(
        &self,
        default: u32,
        create: &[FileCreate],
        relabel: &[FileRelabel],
    ) -> HandleResult<Self> {
        self.derive_file_policy(default, create, relabel, 0)
    }

    /// Enable Shield resource authorization before adding any grants. Empty
    /// rules yield a confined subject with no ambient acquisition rights.
    pub fn with_native_access(
        &self,
        default: u32,
        create: &[FileCreate],
        relabel: &[FileRelabel],
    ) -> HandleResult<Self> {
        self.derive_file_policy(
            default,
            create,
            relabel,
            scarlet_abi::shield::ENFORCE_NATIVE_ACCESS,
        )
    }

    fn derive_file_policy(
        &self,
        default: u32,
        create: &[FileCreate],
        relabel: &[FileRelabel],
        flags: u32,
    ) -> HandleResult<Self> {
        let spec = [
            u64::from(default) | (u64::from(flags) << 32),
            create.as_ptr() as u64,
            create.len() as u64,
            relabel.as_ptr() as u64,
            relabel.len() as u64,
        ];
        // SAFETY: fixed-width specification and borrowed arrays live through the synchronous copy.
        Self::returned(unsafe {
            scarlet_sys::syscall3(
                Syscall::ShieldFilePolicy,
                self.0.as_raw() as usize,
                spec.as_ptr() as usize,
                40,
            )
        })
    }
    /// Derive a fresh policy capability whose file labels use a stable,
    /// nonzero 16-byte domain. Management authority is checked by the kernel.
    pub fn with_file_persistence(&self, domain: &[u8; 16]) -> HandleResult<Self> {
        if *domain == [0; 16] {
            return Err(HandleError::InvalidParameter);
        }
        // SAFETY: the domain is copied synchronously by the kernel.
        Self::returned(unsafe {
            syscall2(
                Syscall::ShieldFilePersistence,
                self.0.as_raw() as usize,
                domain.as_ptr() as usize,
            )
        })
    }
    /// Bind a native inode identity to this policy until the policy is released.
    /// Requires management authority; a different existing binding is rejected.
    pub fn bind_file(&self, file: &Handle, label: u32) -> HandleResult<()> {
        // SAFETY: both live capabilities are validated by the kernel.
        let result = unsafe {
            scarlet_sys::syscall3(
                Syscall::ShieldBindFile,
                self.0.as_raw() as usize,
                file.as_raw() as usize,
                label as usize,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(HandleError::InvalidParameter)
        }
    }
    /// Change inode metadata only when the current subject has an explicit rule.
    pub fn relabel_file(&self, file: &Handle, label: u32) -> HandleResult<()> {
        // SAFETY: native policy identity, retained file and current subject are checked together.
        if unsafe {
            scarlet_sys::syscall3(
                Syscall::ShieldRelabelFile,
                self.0.as_raw() as usize,
                file.as_raw() as usize,
                label as usize,
            )
        } == 0
        {
            Ok(())
        } else {
            Err(HandleError::InvalidParameter)
        }
    }
    /// Apply only a transition explicitly delegated by this immutable policy.
    /// Query authority identifies the policy; it does not grant transitions.
    pub fn transition(&self, label: u32) -> HandleResult<()> {
        // SAFETY: the kernel checks the policy, source subject and identities.
        let result = unsafe {
            syscall2(
                Syscall::ShieldTransition,
                self.0.as_raw() as usize,
                label as usize,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(HandleError::InvalidParameter)
        }
    }
    /// Reserve an explicitly delegated transition for the next successful exec.
    pub fn reserve_exec(&self, label: u32) -> HandleResult<()> {
        // SAFETY: the kernel checks the policy, current subject and native identities.
        if unsafe {
            syscall2(
                Syscall::ShieldReserveExec,
                self.0.as_raw() as usize,
                label as usize,
            )
        } == 0
        {
            Ok(())
        } else {
            Err(HandleError::InvalidParameter)
        }
    }
    /// Returns query authority only; arbitrary assignment remains forbidden.
    pub fn current() -> HandleResult<Self> {
        // SAFETY: no pointer arguments.
        Self::returned(unsafe { syscall0(Syscall::ShieldPolicyCurrent) })
    }
    fn returned(result: usize) -> HandleResult<Self> {
        if result == usize::MAX {
            return Err(HandleError::InvalidParameter);
        }
        // SAFETY: successful syscall returned an owned handle.
        unsafe { Handle::from_raw(result as i32) }.map(Self)
    }
    pub fn from_handle(handle: Handle) -> HandleResult<Self> {
        if handle.object_info().object_type != KernelObjectType::ShieldPolicy {
            return Err(HandleError::InvalidParameter);
        }
        Ok(Self(handle))
    }
    pub fn as_handle(&self) -> &Handle {
        &self.0
    }
    /// Assign the current process before launching children. Requires policy
    /// management authority and an exclusive single-threaded process. Clone,
    /// Environment spawn and exec preserve the assigned identity.
    pub fn apply(&self, label: u32) -> HandleResult<()> {
        // SAFETY: the kernel checks the live capability and label identifier.
        let result = unsafe {
            syscall2(
                Syscall::ShieldApply,
                self.0.as_raw() as usize,
                label as usize,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(HandleError::InvalidParameter)
        }
    }
}

/// Cancel this task's reserved exec transition without consuming an exec.
pub fn clear_exec_transition() -> HandleResult<()> {
    // SAFETY: scalar operation restricted to the current task.
    if unsafe { syscall0(Syscall::ShieldClearExec) } == 0 {
        Ok(())
    } else {
        Err(HandleError::InvalidParameter)
    }
}
/// Monotonically suppress privileged address introspection. Fork/spawn/exec inherit it.
pub fn hide_kernel_addresses() -> HandleResult<()> {
    // SAFETY: tightening this caller's information constraint requires no pointer.
    if unsafe { syscall1(Syscall::ShieldConstrainInformation, 1) } == 0 {
        Ok(())
    } else {
        Err(HandleError::InvalidParameter)
    }
}
pub fn kernel_addresses_hidden() -> bool {
    // SAFETY: scalar query of this caller's inherited restrictions.
    unsafe { syscall0(Syscall::ShieldInformation) & 1 != 0 }
}

/// Select a label authorized by this task's native policy, or zero to clear it.
pub fn file_creation_label(label: u32) -> HandleResult<()> {
    // SAFETY: the kernel checks the current subject and immutable create grants.
    if unsafe { syscall1(Syscall::ShieldCreationLabel, label as usize) } == 0 {
        Ok(())
    } else {
        Err(HandleError::InvalidParameter)
    }
}

pub use scarlet_abi::shield::{SOCKET_LABEL_CLASS, SOCKET_LABEL_CREATE};
/// Select a delegated native local-socket endpoint label. Zero clears the selection.
pub fn set_socket_creation_label(target: Option<u32>) -> HandleResult<()> {
    // SAFETY: no pointers; Shield checks current-subject authority.
    let result = unsafe {
        syscall1(
            Syscall::ShieldSocketCreationLabel,
            target.unwrap_or(0) as usize,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(HandleError::SystemError(-1))
    }
}

/// A named grant stored on an inode. Use ACL_PRINCIPAL or ACL_GROUP as kind.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileAclEntry {
    pub kind: u16,
    pub rights: u16,
    pub id: u32,
}
pub use scarlet_abi::shield::{ACL_GROUP, ACL_PRINCIPAL, VFS_EXECUTE, VFS_READ, VFS_WRITE};

fn file_acl(file: &Handle, operation: usize, address: usize, size: usize) -> HandleResult<usize> {
    // SAFETY: the kernel copies the bounded buffer before returning.
    let result = unsafe {
        syscall4(
            Syscall::ShieldFileAcl,
            file.as_raw() as usize,
            operation,
            address,
            size,
        )
    };
    match result as isize {
        n if n >= 0 => Ok(result),
        -9 => Err(HandleError::InvalidHandle),
        -13 => Err(HandleError::PermissionDenied),
        -95 => Err(HandleError::Unsupported),
        n => Err(HandleError::SystemError(n as i32)),
    }
}

/// Query the entry count with an empty slice or copy the complete ACL.
pub fn read_file_acl(file: &Handle, entries: &mut [FileAclEntry]) -> HandleResult<usize> {
    file_acl(
        file,
        0,
        entries.as_mut_ptr() as usize,
        core::mem::size_of_val(entries),
    )
    .map(|bytes| bytes / 8)
}

/// Replace all additional grants. Entries are sorted by (kind, id). An empty
/// list removes the ACL, leaving the inode mode as its discretionary grant.
pub fn set_file_acl(file: &Handle, entries: &[FileAclEntry]) -> HandleResult<()> {
    let op = if entries.is_empty() { 2 } else { 1 };
    file_acl(
        file,
        op,
        entries.as_ptr() as usize,
        core::mem::size_of_val(entries),
    )
    .map(|_| ())
}

/// Start an unprivileged session, replacing every identity slot and closing
/// handles above stderr. Call in the exclusive child immediately before exec.
///
/// # Safety
/// The caller must relinquish all Rust owners of handles above 2 before use.
/// Such owners could otherwise close a newly reused descriptor on drop.
pub unsafe fn enter_user_session(uid: u32, gid: u32, groups: &[u32]) -> HandleResult<()> {
    // SAFETY: the group slice is borrowed through the synchronous kernel copy.
    let result = unsafe {
        syscall4(
            Syscall::ShieldEnterUserSession,
            uid as usize,
            gid as usize,
            groups.as_ptr() as usize,
            groups.len(),
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(HandleError::PermissionDenied)
    }
}

/// As [`enter_user_session`], leaving the session `authority`, a union of
/// `scarlet_abi::shield::authority` bits that this process holds. The session
/// keeps it through exec and can hand it on, but never gain more.
///
/// # Safety
/// As for [`enter_user_session`].
pub unsafe fn enter_granted_session(
    uid: u32,
    gid: u32,
    groups: &[u32],
    authority: u32,
) -> HandleResult<()> {
    // SAFETY: the group slice is borrowed through the synchronous kernel copy.
    let result = unsafe {
        syscall5(
            Syscall::ShieldEnterGrantedSession,
            uid as usize,
            gid as usize,
            groups.as_ptr() as usize,
            groups.len(),
            authority as usize,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(HandleError::PermissionDenied)
    }
}

pub fn inode_access(handle: &Handle) -> HandleResult<scarlet_abi::shield::RawInodeAccess> {
    let mut access = scarlet_abi::shield::RawInodeAccess::default();
    // SAFETY: access remains exclusively borrowed during the synchronous call.
    let result = unsafe {
        syscall2(
            Syscall::ShieldInodeAccess,
            handle.as_raw() as usize,
            &mut access as *mut _ as usize,
        )
    };
    if result == 0 {
        Ok(access)
    } else {
        Err(HandleError::Unsupported)
    }
}
