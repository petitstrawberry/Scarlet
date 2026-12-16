//! ABI-to-filesystem mappings, independent of distribution layout.

use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};

use crate::{
    fs::vfs_v2::manager::{VfsManager, VfsView},
    sync::IrqRwSpinLock,
};

struct EnvironmentState {
    sealed: bool,
    roots: BTreeMap<String, Arc<VfsView>>,
    /// Network domain processes enter with this Environment. `None` leaves
    /// each process in the network it already acts in.
    #[cfg(feature = "network")]
    network: Option<Arc<crate::network::NetworkManager>>,
    /// User session processes are placed in when they are spawned or
    /// explicitly exec'd into this Environment. `None` keeps the caller's
    /// identity and authority.
    identity: Option<SessionIdentity>,
}

/// An identity: principal, primary group and supplementary groups, with the
/// authority processes keep in it (none unless granted).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionIdentity {
    pub principal: u32,
    pub group: u32,
    pub supplementary: Vec<u32>,
    pub authority: u32,
}

/// Sealing freezes the ABI mapping, not file contents or authorized mounts.
/// Views never refer back to their environment or to tasks.
pub struct Environment {
    state: IrqRwSpinLock<EnvironmentState>,
}

impl Environment {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: IrqRwSpinLock::new(EnvironmentState {
                sealed: false,
                roots: BTreeMap::new(),
                #[cfg(feature = "network")]
                network: None,
                identity: None,
            }),
        })
    }

    pub fn set_root(&self, abi: String, view: Arc<VfsView>) -> Result<(), &'static str> {
        if crate::abi::AbiRegistry::instantiate(&abi).is_none() {
            return Err("unknown ABI");
        }
        let mut state = self.state.write();
        if state.sealed {
            return Err("environment is sealed");
        }
        if state.roots.contains_key(&abi) {
            return Err("ABI root already registered");
        }
        state.roots.insert(abi, view);
        Ok(())
    }

    pub fn remove_root(&self, abi: &str) -> Result<(), &'static str> {
        let mut state = self.state.write();
        if state.sealed {
            return Err("environment is sealed");
        }
        state.roots.remove(abi).ok_or("ABI root not registered")?;
        Ok(())
    }

    /// Give processes entering this Environment `network`.
    #[cfg(feature = "network")]
    pub fn set_network(
        &self,
        network: Arc<crate::network::NetworkManager>,
    ) -> Result<(), &'static str> {
        let mut state = self.state.write();
        if state.sealed {
            return Err("environment is sealed");
        }
        if state.network.is_some() {
            return Err("environment network already set");
        }
        state.network = Some(network);
        Ok(())
    }

    /// The network domain processes enter with this Environment, if any.
    #[cfg(feature = "network")]
    pub fn network(&self) -> Option<Arc<crate::network::NetworkManager>> {
        self.state.read().network.clone()
    }

    /// Place processes entering this Environment in `identity`, with no
    /// authority.
    pub fn set_identity(&self, identity: SessionIdentity) -> Result<(), &'static str> {
        let mut state = self.state.write();
        if state.sealed {
            return Err("environment is sealed");
        }
        if state.identity.is_some() {
            return Err("environment identity already set");
        }
        state.identity = Some(identity);
        Ok(())
    }

    /// Let processes entering this Environment keep `authority` in its
    /// identity, as a container's root keeps docker's default capabilities.
    /// The identity must be set first.
    pub fn set_authority(&self, authority: u32) -> Result<(), &'static str> {
        let mut state = self.state.write();
        if state.sealed {
            return Err("environment is sealed");
        }
        let identity = state
            .identity
            .as_mut()
            .ok_or("environment identity not set")?;
        identity.authority = authority;
        Ok(())
    }

    /// The identity processes enter with this Environment, if any.
    pub fn identity(&self) -> Option<SessionIdentity> {
        self.state.read().identity.clone()
    }

    pub fn seal(&self) -> Result<(), &'static str> {
        let mut state = self.state.write();
        if state.roots.is_empty() {
            return Err("environment has no ABI roots");
        }
        state.sealed = true;
        Ok(())
    }

    pub fn root(&self, abi: &str) -> Result<Arc<VfsView>, &'static str> {
        let state = self.state.read();
        if !state.sealed {
            return Err("environment is not sealed");
        }
        state
            .roots
            .get(abi)
            .cloned()
            .ok_or("ABI unavailable in environment")
    }

    pub(crate) fn roots(&self) -> Vec<(String, Arc<VfsView>)> {
        self.state
            .read()
            .roots
            .iter()
            .map(|(abi, view)| (abi.clone(), view.clone()))
            .collect()
    }

    pub fn is_sealed(&self) -> bool {
        self.state.read().sealed
    }

    /// Copy every ABI mount namespace before publishing a derived environment.
    pub fn clone_mount_namespaces(&self) -> Result<Arc<Self>, &'static str> {
        let _composition = super::syscall::lock_composition();
        let roots = {
            let state = self.state.read();
            if !state.sealed {
                return Err("environment is not sealed");
            }
            state.roots.clone()
        };
        let result = Self::new();
        let mut copies: alloc::vec::Vec<(Arc<VfsView>, Arc<VfsView>)> = alloc::vec::Vec::new();
        for (abi, view) in roots {
            let copied = if let Some((_, copied)) = copies
                .iter()
                .find(|(original, _)| Arc::ptr_eq(original, &view))
            {
                copied.clone()
            } else {
                let source = VfsManager::from_view(view.clone());
                let copy = VfsManager::clone_mount_namespace_deep(&source)
                    .map_err(|_| "failed to clone mount namespace")?
                    .view();
                copies.push((view, copy.clone()));
                copy
            };
            result.set_root(abi, copied)?;
        }
        result.seal()?;
        Ok(result)
    }
}

/// Authority belongs to the handle, not the process name or handle metadata.
#[derive(Clone)]
pub struct EnvironmentHandle {
    pub environment: Arc<Environment>,
    pub writable: bool,
}

#[derive(Clone)]
pub struct ViewHandle {
    pub view: Arc<VfsView>,
    pub writable: bool,
}
