//! Shared fencing for registry assignments across Hub, CLI and Wire.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use fl_core::store::StoreError;
use serde::{Deserialize, Serialize};

use crate::private::open_private_lock;
use crate::{AnyStore, BackendKind, StoreOptions};

#[derive(Debug, thiserror::Error)]
pub enum RegistryAuthorityError {
    #[error("workspace registry file identity changed; retry")]
    IdentityChanged,
    #[error("workspace registry assignment or lifecycle operation is in progress; retry")]
    Busy,
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("registry authority fence: {0}")]
    Lock(#[source] io::Error),
}

/// The canonical file namespace and backend reported by the store that is actually open.
/// Only compare this with another locally acquired guard. Do not open a path received over RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryAuthorityIdentity {
    store_path: PathBuf,
    store_kind: BackendKind,
}

impl RegistryAuthorityIdentity {
    /// Read the binding from an already-open Store for a local control request.
    /// A request without an unambiguous file binding must use its own Store.
    pub fn from_store(store: &AnyStore) -> Result<Self, RegistryAuthorityError> {
        let store_path = store.registry_path()?;
        verify_registry_path(&store_path)?;
        if store_path.to_str().is_none() {
            return Err(RegistryAuthorityError::IdentityChanged);
        }
        Ok(Self {
            store_path,
            store_kind: store.kind(),
        })
    }
}

/// Hold from the final assignment check through the resulting effects. Owner assignment
/// writers (Recast and Owner Git import) take it exclusively before their first write.
/// Acquisition never waits, including when called with a store handle already open.
#[derive(Debug)]
pub struct RegistryAuthorityGuard {
    file: File,
    identity: RegistryAuthorityIdentity,
}

pub(crate) fn imports_agent_assignment(events: &[fl_core::agent::RegistryEvent]) -> bool {
    use fl_core::agent::RegistryEventKind;
    events.iter().any(|event| {
        matches!(
            event.kind,
            RegistryEventKind::AgentUpsert(_) | RegistryEventKind::AgentRetire { .. }
        )
    })
}

impl RegistryAuthorityGuard {
    /// File-backed ordinary agent imports share the physical lifecycle lock. A memory
    /// store has no process-shared lifecycle, so it has no file guard to acquire.
    pub(crate) fn for_import(
        path: Option<PathBuf>,
        kind: BackendKind,
    ) -> Result<Option<Self>, StoreError> {
        path.map(|p| {
            Self::acquire_for_bound_file(p, kind, true)
                .map_err(|err| StoreError::InvalidState(err.to_string()))
        })
        .transpose()
    }

    pub fn acquire(store: &AnyStore, exclusive: bool) -> Result<Self, RegistryAuthorityError> {
        Self::acquire_for_bound_file(store.registry_path()?, store.kind(), exclusive)
    }

    /// Use the physical path and engine of a previously opened local registry.
    /// This lets a caller wait for authority without retaining a redb handle.
    pub fn acquire_for_bound_file(
        store_path: PathBuf,
        store_kind: BackendKind,
        exclusive: bool,
    ) -> Result<Self, RegistryAuthorityError> {
        verify_registry_path(&store_path)?;
        let mut lock_path = store_path.as_os_str().to_owned();
        lock_path.push(".agent-authority.lock");
        let file =
            open_private_lock(Path::new(&lock_path)).map_err(RegistryAuthorityError::Lock)?;
        let result = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match result {
            Ok(()) => {
                let guard = Self {
                    file,
                    identity: RegistryAuthorityIdentity {
                        store_path,
                        store_kind,
                    },
                };
                verify_registry_path(&guard.identity.store_path)?;
                Ok(guard)
            }
            Err(TryLockError::WouldBlock) => Err(RegistryAuthorityError::Busy),
            Err(TryLockError::Error(error)) => Err(RegistryAuthorityError::Lock(error)),
        }
    }

    pub fn identity(&self) -> &RegistryAuthorityIdentity {
        &self.identity
    }

    fn verify_store(&self, store: &AnyStore) -> Result<(), RegistryAuthorityError> {
        if store.kind() != self.identity.store_kind
            || store.registry_path()? != self.identity.store_path
        {
            return Err(RegistryAuthorityError::IdentityChanged);
        }
        verify_registry_path(&self.identity.store_path)
    }

    pub fn reopen_store(&self) -> Result<AnyStore, RegistryAuthorityError> {
        self.reopen_store_with_redb_retries(StoreOptions::default().retries)
    }

    /// Reopen without waiting for an existing redb writer.
    pub fn try_reopen_store(&self) -> Result<AnyStore, RegistryAuthorityError> {
        self.reopen_store_with_redb_retries(0)
    }

    fn reopen_store_with_redb_retries(
        &self,
        redb_retries: u32,
    ) -> Result<AnyStore, RegistryAuthorityError> {
        let path = &self.identity.store_path;
        verify_registry_path(path)?;
        let store = AnyStore::reopen_registry_file_with_redb_retries(
            path,
            self.identity.store_kind,
            redb_retries,
        )?;
        self.verify_store(&store)?;
        Ok(store)
    }
}

impl Drop for RegistryAuthorityGuard {
    fn drop(&mut self) {
        // Closing alone could leave a fork-inherited descriptor holding the lock until exec.
        let _ = self.file.unlock();
    }
}

fn verify_registry_path(path: &Path) -> Result<(), RegistryAuthorityError> {
    let failed = RegistryAuthorityError::IdentityChanged;
    let metadata = path
        .symlink_metadata()
        .map_err(|_| RegistryAuthorityError::IdentityChanged)?;
    if !metadata.is_file() || path.canonicalize().as_deref().ok() != Some(path) {
        return Err(failed);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Independent pathnames for one file would create independent locks.
        if metadata.nlink() != 1 {
            return Err(failed);
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn registry_guard_and_reopen_stay_on_the_file_opened_before_alias_retarget() {
        use std::os::unix::fs::symlink;

        for (kind, extension) in [(BackendKind::Ferro, "fls"), (BackendKind::Redb, "redb")] {
            let dir = tempfile::tempdir().unwrap();
            let real = dir.path().join("original").with_extension(extension);
            let other = dir.path().join("other").with_extension(extension);
            let alias = dir.path().join("alias").with_extension(extension);
            let opts = crate::StoreOptions {
                backend: Some(kind),
                ..crate::StoreOptions::default()
            };
            drop(crate::open_store_with(&real, &opts).unwrap());
            drop(crate::open_store_with(&other, &opts).unwrap());
            symlink(&real, &alias).unwrap();
            let opened = crate::open_store_with(&alias, &opts).unwrap();

            fs::remove_file(&alias).unwrap();
            symlink(&other, &alias).unwrap();
            let shared = RegistryAuthorityGuard::acquire(&opened, false).unwrap();
            drop(opened);

            let same = shared.reopen_store().unwrap();
            assert_eq!(same.registry_path().unwrap(), real.canonicalize().unwrap());
            assert!(matches!(
                RegistryAuthorityGuard::acquire(&same, true),
                Err(RegistryAuthorityError::Busy)
            ));
            let changed = crate::open_store_with(&alias, &opts).unwrap();
            assert!(matches!(
                shared.verify_store(&changed),
                Err(RegistryAuthorityError::IdentityChanged)
            ));
            assert!(RegistryAuthorityGuard::acquire(&changed, true).is_ok());
        }
    }

    #[test]
    fn registry_guard_rejects_a_replaced_pinned_file_and_hardlinks() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("original.fls");
        let other = dir.path().join("other.fls");
        let moved = dir.path().join("moved.fls");
        let store = crate::open_store(&real).unwrap();
        drop(crate::open_store(&other).unwrap());
        let guard = RegistryAuthorityGuard::acquire(&store, false).unwrap();
        fs::rename(&real, &moved).unwrap();
        std::os::unix::fs::symlink(&other, &real).unwrap();
        assert!(matches!(
            guard.reopen_store(),
            Err(RegistryAuthorityError::IdentityChanged)
        ));
        assert!(matches!(
            RegistryAuthorityGuard::acquire(&store, false),
            Err(RegistryAuthorityError::IdentityChanged)
        ));
        fs::remove_file(&real).unwrap();
        fs::rename(&moved, &real).unwrap();
        fs::hard_link(&real, &moved).unwrap();
        assert!(matches!(
            RegistryAuthorityGuard::acquire(&store, false),
            Err(RegistryAuthorityError::IdentityChanged)
        ));
    }
}
