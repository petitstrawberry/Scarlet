//! ABI-neutral process identities and delegable authority. Numeric identity
//! zero has no special power here; authority is checked independently.
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Principal(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Group(pub u32);

/// An originating identity, its active identity, and an identity retained for
/// a reversible transition. ABI adapters decide the meaning of each slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identities<T: Copy + Eq> {
    pub base: T,
    pub active: T,
    pub retained: T,
}
impl<T: Copy + Eq> Identities<T> {
    pub fn all(id: T) -> Self {
        Self {
            base: id,
            active: id,
            retained: id,
        }
    }
    pub fn contains(&self, id: T) -> bool {
        self.base == id || self.active == id || self.retained == id
    }
    fn admits(&self, next: Self) -> bool {
        self.contains(next.base) && self.contains(next.active) && self.contains(next.retained)
    }
}

pub const CHANGE_PRINCIPAL: u32 = 1;
pub const CHANGE_GROUPS: u32 = 2;
pub const MANAGE_MOUNTS: u32 = 4;
pub const MANAGE_RESOURCES: u32 = 8;
pub const MANAGE_OWNERS: u32 = 16;
pub const MANAGE_DEVICES: u32 = 32;
pub const MANAGE_LAYOUT: u32 = 64;
pub const MANAGE_SCHEDULING: u32 = 128;
pub const MANAGE_DELEGATION: u32 = 256;
pub const RESERVE_WAKE: u32 = 512;
pub const INHIBIT_SUSPEND: u32 = 1024;
pub const MANAGE_TRAFFIC: u32 = 2048;
pub const MANAGE_RECLAIM: u32 = 4096;
pub const OVERRIDE_DAC: u32 = 8192;
pub const MANAGE_MODULES: u32 = 16384;
pub const ALL_AUTHORITY: u32 = CHANGE_PRINCIPAL
    | CHANGE_GROUPS
    | MANAGE_MOUNTS
    | MANAGE_RESOURCES
    | MANAGE_OWNERS
    | MANAGE_DEVICES
    | MANAGE_LAYOUT
    | MANAGE_SCHEDULING
    | MANAGE_DELEGATION
    | RESERVE_WAKE
    | INHIBIT_SUSPEND
    | MANAGE_TRAFFIC
    | MANAGE_RECLAIM
    | OVERRIDE_DAC
    | MANAGE_MODULES;
pub const MAX_GROUPS: usize = 65536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActiveIdentity {
    pub principal: Principal,
    pub group: Group,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credentials {
    principals: Identities<Principal>,
    groups: Identities<Group>,
    supplementary: Vec<Group>,
    permitted: u32,
    active: u32,
    inheritable: u32,
    delegable: u32,
    exec_reserved: Option<u32>,
}
impl Credentials {
    /// Initial kernel-created task authority. Fork/spawn/exec must inherit the
    /// caller's credentials instead of obtaining a fresh bootstrap grant.
    pub(crate) fn bootstrap() -> Self {
        Self {
            principals: Identities::all(Principal(0)),
            groups: Identities::all(Group(0)),
            supplementary: Vec::new(),
            permitted: ALL_AUTHORITY,
            active: ALL_AUTHORITY,
            inheritable: 0,
            delegable: ALL_AUTHORITY,
            exec_reserved: None,
        }
    }
    /// Replace all identity slots together and permanently relinquish authority.
    pub(crate) fn enter_user_session(
        &mut self,
        principal: Principal,
        group: Group,
        supplementary: Vec<Group>,
    ) -> Result<(), ()> {
        if !self.permits(CHANGE_PRINCIPAL | CHANGE_GROUPS) {
            return Err(());
        }
        self.set_supplementary(supplementary)?;
        self.principals = Identities::all(principal);
        self.groups = Identities::all(group);
        self.permitted = 0;
        self.active = 0;
        self.inheritable = 0;
        self.delegable = 0;
        self.exec_reserved = Some(0);
        Ok(())
    }

    /// Enter a session that keeps `authority`, all of which the caller holds.
    pub(crate) fn enter_granted_session(
        &mut self,
        principal: Principal,
        group: Group,
        supplementary: Vec<Group>,
        authority: u32,
    ) -> Result<(), ()> {
        if !self.permits(authority) {
            return Err(());
        }
        self.enter_user_session(principal, group, supplementary)?;
        if authority != 0 {
            self.grant_session_authority(authority);
        }
        Ok(())
    }

    /// Give a session just entered `authority` to keep, through exec as well.
    /// Whoever grants it, an Environment's granter or a login, has held it.
    pub(crate) fn grant_session_authority(&mut self, authority: u32) {
        self.permitted = authority;
        self.active = authority;
        self.inheritable = authority;
        self.exec_reserved = Some(authority);
    }

    /// Whether these credentials are exactly the session `enter_user_session`
    /// would produce for these identities: no authority left to drop.
    pub(crate) fn is_user_session(
        &self,
        principal: Principal,
        group: Group,
        supplementary: &[Group],
    ) -> bool {
        self.principals == Identities::all(principal)
            && self.groups == Identities::all(group)
            && self.supplementary == supplementary
            && self.permitted == 0
            && self.active == 0
            && self.inheritable == 0
            && self.delegable == 0
    }

    pub fn principals(&self) -> Identities<Principal> {
        self.principals
    }
    pub fn groups(&self) -> Identities<Group> {
        self.groups
    }
    pub fn supplementary(&self) -> &[Group] {
        &self.supplementary
    }
    pub fn identity(&self) -> ActiveIdentity {
        ActiveIdentity {
            principal: self.principals.active,
            group: self.groups.active,
        }
    }
    pub fn permits_owner_change(
        &self,
        owner: ActiveIdentity,
        principal: Option<Principal>,
        group: Option<Group>,
    ) -> bool {
        self.permits(MANAGE_OWNERS)
            || (self.identity().principal == owner.principal
                && principal.is_none_or(|next| next == owner.principal)
                && group.is_none_or(|next| {
                    self.groups().contains(next) || self.supplementary().contains(&next)
                }))
    }
    pub fn permits(&self, authority: u32) -> bool {
        self.active & authority == authority
    }
    pub fn permitted_authority(&self) -> u32 {
        self.permitted
    }
    pub fn active_authority(&self) -> u32 {
        self.active
    }
    pub fn set_principals(&mut self, next: Identities<Principal>) -> Result<(), ()> {
        if !self.permits(CHANGE_PRINCIPAL) && !self.principals.admits(next) {
            return Err(());
        }
        self.principals = next;
        Ok(())
    }
    pub fn set_groups(&mut self, next: Identities<Group>) -> Result<(), ()> {
        if !self.permits(CHANGE_GROUPS) && !self.groups.admits(next) {
            return Err(());
        }
        self.groups = next;
        Ok(())
    }
    pub fn set_supplementary(&mut self, mut groups: Vec<Group>) -> Result<(), ()> {
        if !self.permits(CHANGE_GROUPS) || groups.len() > MAX_GROUPS {
            return Err(());
        }
        groups.sort_unstable_by_key(|group| group.0);
        self.supplementary = groups;
        Ok(())
    }
    /// Drop the ceiling permanently or reactivate previously delegated power.
    /// Changing an identifier (even to zero) cannot enlarge that ceiling.
    pub fn set_authority(&mut self, permitted: u32, active: u32) -> Result<(), ()> {
        if permitted & !self.permitted != 0 || active & !permitted != 0 {
            return Err(());
        }
        self.permitted = permitted;
        self.active = active;
        if let Some(reserved) = self.exec_reserved {
            self.exec_reserved = Some(reserved & permitted);
        }
        Ok(())
    }
    pub fn inheritable_authority(&self) -> u32 {
        self.inheritable
    }
    pub fn delegable_authority(&self) -> u32 {
        self.delegable
    }
    /// Remove future delegation possibilities without revoking existing grants.
    /// The ceiling and its reductions are inherited through fork and exec.
    pub fn drop_delegable_authority(&mut self, authority: u32) -> Result<(), ()> {
        if !self.permits(MANAGE_DELEGATION) {
            return Err(());
        }
        self.delegable &= !authority;
        Ok(())
    }
    pub fn exec_reserved_authority(&self) -> Option<u32> {
        self.exec_reserved
    }
    pub fn set_inheritable_authority(&mut self, authority: u32) -> Result<(), ()> {
        if authority & !((self.permitted & self.delegable) | self.inheritable) != 0 {
            return Err(());
        }
        self.inheritable = authority;
        if let Some(reserved) = self.exec_reserved {
            self.exec_reserved = Some(reserved & authority);
        }
        Ok(())
    }
    /// Reserve only already permitted and explicitly inheritable authority.
    pub fn reserve_exec_authority(&mut self, authority: u32) -> Result<(), ()> {
        if authority & !(self.permitted & self.inheritable) != 0 {
            return Err(());
        }
        self.exec_reserved = Some(authority);
        Ok(())
    }
    /// An ABI may restore its unrestricted exec mode only within the existing
    /// ceiling. This grants no identity or capability by numeric principal.
    pub(crate) fn clear_exec_reservation(&mut self) {
        self.exec_reserved = None;
    }
    /// Enforced by the native executor for every target ABI, on its staged image.
    pub(crate) fn apply_exec_reservation(&mut self) {
        if let Some(reserved) = self.exec_reserved {
            let authority = reserved & self.permitted & self.inheritable;
            self.permitted = authority;
            self.active = authority;
            self.exec_reserved = Some(authority);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test_case]
    fn a_granted_session_keeps_its_authority_through_exec() {
        let mut credentials = Credentials::bootstrap();
        credentials
            .enter_user_session(Principal(0), Group(0), alloc::vec![])
            .unwrap();
        let granted = MANAGE_OWNERS | CHANGE_PRINCIPAL | CHANGE_GROUPS | OVERRIDE_DAC;
        credentials.grant_session_authority(granted);
        assert!(credentials.permits(MANAGE_OWNERS));
        credentials.apply_exec_reservation();
        assert_eq!(credentials.active_authority(), granted);
        assert_eq!(credentials.permitted_authority(), granted);
        // What was not granted stays out of reach.
        assert!(!credentials.permits(MANAGE_MOUNTS));
        assert!(
            credentials
                .set_authority(granted | MANAGE_MOUNTS, granted)
                .is_err()
        );
    }
    #[test_case]
    fn a_session_is_granted_only_authority_its_caller_holds() {
        let granted = MANAGE_OWNERS | CHANGE_PRINCIPAL | CHANGE_GROUPS | OVERRIDE_DAC;
        let enter = |credentials: &mut Credentials, authority| {
            credentials.enter_granted_session(Principal(0), Group(0), Vec::new(), authority)
        };
        let mut credentials = Credentials::bootstrap();
        enter(&mut credentials, granted).unwrap();
        credentials.apply_exec_reservation();
        assert_eq!(credentials.active_authority(), granted);
        assert_eq!(credentials.permitted_authority(), granted);
        assert_eq!(credentials.delegable_authority(), 0);
        // A session starts others with no more than its own authority, and a
        // refused request changes nothing.
        let saved = credentials.clone();
        assert!(enter(&mut credentials, granted | MANAGE_MOUNTS).is_err());
        assert!(enter(&mut credentials, u32::MAX).is_err());
        assert_eq!(credentials, saved);
        enter(&mut credentials, 0).unwrap();
        assert!(credentials.is_user_session(Principal(0), Group(0), &[]));
        assert!(enter(&mut credentials, 0).is_err());
    }
    #[test_case]
    fn user_session_replaces_saved_ids_and_drops_every_authority_ceiling() {
        let mut credentials = Credentials::bootstrap();
        credentials
            .set_inheritable_authority(ALL_AUTHORITY)
            .unwrap();
        credentials.reserve_exec_authority(ALL_AUTHORITY).unwrap();
        credentials
            .enter_user_session(Principal(1001), Group(1002), alloc::vec![Group(42)])
            .unwrap();
        assert_eq!(credentials.principals(), Identities::all(Principal(1001)));
        assert_eq!(credentials.groups(), Identities::all(Group(1002)));
        assert_eq!(credentials.supplementary(), &[Group(42)]);
        assert_eq!(credentials.delegable_authority(), 0);
        assert_eq!(credentials.inheritable_authority(), 0);
        assert_eq!(credentials.exec_reserved_authority(), Some(0));
        credentials.apply_exec_reservation();
        assert_eq!(credentials.active_authority(), 0);
        assert_eq!(credentials.permitted_authority(), 0);
        let saved = credentials.clone();
        assert!(
            credentials
                .enter_user_session(Principal(0), Group(0), Vec::new())
                .is_err()
        );
        assert_eq!(credentials, saved);
    }

    #[test_case]
    fn exec_reservations_cannot_exceed_the_delegated_ceiling_or_modify_a_failed_image_source() {
        let mut source = Credentials::bootstrap();
        assert_eq!(source.reserve_exec_authority(MANAGE_SCHEDULING), Err(()));
        source.set_inheritable_authority(MANAGE_SCHEDULING).unwrap();
        source.reserve_exec_authority(MANAGE_SCHEDULING).unwrap();
        let original = source.clone();
        let mut image = source.clone();
        image.apply_exec_reservation();
        assert_eq!(source, original);
        assert_eq!(image.active_authority(), MANAGE_SCHEDULING);
        assert_eq!(image.permitted_authority(), MANAGE_SCHEDULING);
        assert_eq!(image.set_authority(ALL_AUTHORITY, ALL_AUTHORITY), Err(()));
        image.set_inheritable_authority(0).unwrap();
        image.apply_exec_reservation();
        assert_eq!(image.active_authority(), 0);
        assert_eq!(image.permitted_authority(), 0);
    }

    #[test_case]
    fn identity_authority_is_not_derived_from_numeric_zero() {
        let mut creds = Credentials::bootstrap();
        creds.set_authority(0, 0).unwrap();
        let saved = creds.clone();
        assert!(
            creds
                .set_principals(Identities::all(Principal(123)))
                .is_err()
        );
        assert!(creds.set_groups(Identities::all(Group(123))).is_err());
        assert!(creds.set_supplementary(alloc::vec![Group(123)]).is_err());
        assert!(creds.set_authority(ALL_AUTHORITY, ALL_AUTHORITY).is_err());
        assert_eq!(creds, saved);
    }
    #[test_case]
    fn identity_retained_transitions_and_fork_copies_do_not_mint_authority() {
        let mut parent = Credentials::bootstrap();
        parent
            .set_principals(Identities {
                base: Principal(1),
                active: Principal(2),
                retained: Principal(3),
            })
            .unwrap();
        parent
            .set_supplementary(alloc::vec![Group(5), Group(4)])
            .unwrap();
        let mut child = parent.clone();
        child.set_authority(0, 0).unwrap();
        child.set_principals(Identities::all(Principal(3))).unwrap();
        assert!(child.set_principals(Identities::all(Principal(2))).is_err());
        assert!(parent.permits(CHANGE_PRINCIPAL));
        assert_eq!(child.supplementary(), &[Group(4), Group(5)]);
        assert_eq!(parent.principals().active, Principal(2));
    }
}
