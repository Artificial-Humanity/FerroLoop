//! Serialize local project mutations across Hub and CLI processes.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

use crate::lifecycle::LifecycleError;
use crate::project_init::{InitError, conflict, failed};

static LOCAL_CONFIG_LOCKS: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
static CONFIG_RELEASED: Condvar = Condvar::new();

fn busy() -> InitError {
    conflict("project configuration is busy; retry")
}

/// Lock the config namespace, whose file is replaced on each write. A config symlink uses
/// its target's namespace. Keep the empty sidecar so separate openers always lock one inode.
pub(crate) fn target_path(path: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(_) => path.canonicalize(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let name = path
                .file_name()
                .ok_or_else(|| io::Error::other("path has no file name"))?;
            let dir = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            Ok(dir.canonicalize()?.join(name))
        }
        Err(err) => Err(err),
    }
}

fn lock_path(config: &Path, suffix: &str) -> io::Result<PathBuf> {
    let dir = config
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fl_store::private::create_private_dir_all(dir)?;
    let mut path = target_path(config)?.into_os_string();
    path.push(suffix);
    Ok(PathBuf::from(path))
}

fn open_lock(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    let named = fs::symlink_metadata(path)?;
    if !opened.is_file() || !named.is_file() {
        return Err(io::Error::other(
            "requires a regular lock file without symlinks",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.uid() != unsafe { libc::geteuid() }
            || opened.mode() & 0o777 != 0o600
            || opened.nlink() != 1
            || opened.dev() != named.dev()
            || opened.ino() != named.ino()
        {
            return Err(io::Error::other("requires one user-owned 0600 lock inode"));
        }
    }
    Ok(file)
}

// The registry mutex only protects membership. The fenced path never waits for
// an edit to finish, and edits to independent configurations never conflict.
struct LocalConfigGuard(PathBuf);

impl LocalConfigGuard {
    fn acquire(path: PathBuf, wait: bool) -> Result<Self, InitError> {
        let mut held = LOCAL_CONFIG_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        while held.contains(&path) {
            if !wait {
                return Err(busy());
            }
            held = CONFIG_RELEASED
                .wait(held)
                .unwrap_or_else(|e| e.into_inner());
        }
        held.insert(path.clone());
        Ok(Self(path))
    }
}

impl Drop for LocalConfigGuard {
    fn drop(&mut self) {
        LOCAL_CONFIG_LOCKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
        CONFIG_RELEASED.notify_all();
    }
}

/// Hold for the entire configuration or project topology mutation.
pub struct ProjectConfigGuard {
    file: File,
    _local: LocalConfigGuard,
}

impl Drop for ProjectConfigGuard {
    fn drop(&mut self) {
        // Closing alone could leave a fork-inherited descriptor holding the lock until exec.
        let _ = self.file.unlock();
    }
}

pub(crate) fn acquire(config: &Path, wait_local: bool) -> Result<ProjectConfigGuard, InitError> {
    acquire_for(config, ".projects.lock", wait_local)
}

/// Serialize topology edits between the config-bearing flows and the Director API, even
/// when the two callers use different config paths. Take this before opening the store.
pub(crate) fn acquire_topology(store: &Path) -> Result<ProjectConfigGuard, InitError> {
    acquire_for(&fl_store::store_identity(store), ".director.lock", false)
}

/// Excludes Owner assignment changes for the duration of a lifecycle decision and its effects.
/// The lock keys on the opened store file, independent of the runtime endpoint or of whether
/// FerroStore is opened through its server. Operations never wait for this guard while holding
/// a Hub store or persona guard.
///
/// Runtime entry points hold it from the final assignment check through their effects.
/// The Hub's assignment entry points (Recast and Owner Git import) take it exclusively before
/// their first write. The registry transaction still checks the caller's policy at commit.
#[derive(Debug)]
pub struct RegistryAuthorityGuard {
    file: File,
    store_path: PathBuf,
    store_kind: fl_store::BackendKind,
}

impl RegistryAuthorityGuard {
    fn verify_store(&self, store: &fl_store::AnyStore) -> Result<(), LifecycleError> {
        if store.kind() != self.store_kind || store.registry_path()? != self.store_path {
            return Err(registry_path_changed());
        }
        verify_registry_path(&self.store_path)
    }

    pub(crate) fn reopen_store(&self) -> Result<fl_store::AnyStore, LifecycleError> {
        verify_registry_path(&self.store_path)?;
        let store = fl_store::AnyStore::reopen_registry_file(&self.store_path, self.store_kind)?;
        self.verify_store(&store)?;
        Ok(store)
    }
}

impl Drop for RegistryAuthorityGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn registry_path_changed() -> LifecycleError {
    LifecycleError::Conflict("workspace registry file identity changed; retry".into())
}

fn verify_registry_path(path: &Path) -> Result<(), LifecycleError> {
    let metadata = path
        .symlink_metadata()
        .map_err(|_| registry_path_changed())?;
    if !metadata.is_file() || path.canonicalize().as_deref().ok() != Some(path) {
        return Err(registry_path_changed());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Independent pathnames for one file would create independent locks.
        if metadata.nlink() != 1 {
            return Err(registry_path_changed());
        }
    }
    Ok(())
}

pub(crate) fn acquire_registry_authority(
    store: &fl_store::AnyStore,
    exclusive: bool,
) -> Result<RegistryAuthorityGuard, LifecycleError> {
    let store_path = store.registry_path()?;
    verify_registry_path(&store_path)?;
    let io = |error| LifecycleError::Store(format!("registry authority fence: {error}"));
    let mut lock_path = store_path.as_os_str().to_owned();
    lock_path.push(".agent-authority.lock");
    let lock_path = PathBuf::from(lock_path);
    let file = open_lock(&lock_path).map_err(io)?;
    let result = if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    match result {
        Ok(()) => {
            verify_registry_path(&store_path)?;
            Ok(RegistryAuthorityGuard {
                file,
                store_path,
                store_kind: store.kind(),
            })
        }
        Err(TryLockError::WouldBlock) => Err(LifecycleError::Conflict(
            "workspace registry assignment or lifecycle operation is in progress; retry".into(),
        )),
        Err(TryLockError::Error(error)) => Err(io(error)),
    }
}

fn acquire_for(
    path: &Path,
    suffix: &str,
    wait_local: bool,
) -> Result<ProjectConfigGuard, InitError> {
    let io = |err| failed(format!("project lock for {}: {err}", path.display()));
    let lock_path = lock_path(path, suffix).map_err(io)?;
    let local = LocalConfigGuard::acquire(lock_path, wait_local)?;
    let file = open_lock(&local.0).map_err(io)?;
    match file.try_lock() {
        Ok(()) => Ok(ProjectConfigGuard {
            file,
            _local: local,
        }),
        Err(TryLockError::WouldBlock) => Err(busy()),
        Err(TryLockError::Error(err)) => Err(io(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_project_configurations_do_not_contend() {
        let dir = tempfile::tempdir().unwrap();
        let one = dir.path().join("one/config.toml");
        let two = dir.path().join("two/config.toml");
        let _one = acquire(&one, true).unwrap();
        assert!(matches!(acquire(&one, false), Err(InitError::Conflict(_))));
        let _two = acquire(&two, false).unwrap();
    }

    #[test]
    fn dropping_the_project_config_guard_releases_other_descriptor_references() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = acquire(&path, true).unwrap();
        let inherited = original.file.try_clone().unwrap();
        drop(original);
        let _next = acquire(&path, false).unwrap();
        drop(inherited);
    }

    #[cfg(unix)]
    #[test]
    fn registry_guard_and_reopen_stay_on_the_file_opened_before_alias_retarget() {
        use fl_store::BackendKind;
        use std::os::unix::fs::symlink;

        for (kind, extension) in [(BackendKind::Ferro, "fls"), (BackendKind::Redb, "redb")] {
            let dir = tempfile::tempdir().unwrap();
            let real = dir.path().join("original").with_extension(extension);
            let other = dir.path().join("other").with_extension(extension);
            let alias = dir.path().join("alias").with_extension(extension);
            let opts = fl_store::StoreOptions {
                backend: Some(kind),
                ..fl_store::StoreOptions::default()
            };
            drop(fl_store::open_store_with(&real, &opts).unwrap());
            drop(fl_store::open_store_with(&other, &opts).unwrap());
            symlink(&real, &alias).unwrap();
            let opened = fl_store::open_store_with(&alias, &opts).unwrap();

            fs::remove_file(&alias).unwrap();
            symlink(&other, &alias).unwrap();
            let shared = acquire_registry_authority(&opened, false).unwrap();
            drop(opened);

            let same = shared.reopen_store().unwrap();
            assert_eq!(same.registry_path().unwrap(), real.canonicalize().unwrap());
            assert!(matches!(
                acquire_registry_authority(&same, true),
                Err(LifecycleError::Conflict(_))
            ));
            let changed = fl_store::open_store_with(&alias, &opts).unwrap();
            assert!(matches!(
                shared.verify_store(&changed),
                Err(LifecycleError::Conflict(_))
            ));
            assert!(acquire_registry_authority(&changed, true).is_ok());
        }
    }

    #[cfg(unix)]
    #[test]
    fn registry_guard_rejects_a_replaced_pinned_file_and_hardlinks() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("original.fls");
        let other = dir.path().join("other.fls");
        let moved = dir.path().join("moved.fls");
        let store = fl_store::open_store(&real).unwrap();
        drop(fl_store::open_store(&other).unwrap());
        let guard = acquire_registry_authority(&store, false).unwrap();
        fs::rename(&real, &moved).unwrap();
        std::os::unix::fs::symlink(&other, &real).unwrap();
        assert!(matches!(
            guard.reopen_store(),
            Err(LifecycleError::Conflict(_))
        ));
        assert!(matches!(
            acquire_registry_authority(&store, false),
            Err(LifecycleError::Conflict(_))
        ));
        fs::remove_file(&real).unwrap();
        fs::rename(&moved, &real).unwrap();
        fs::hard_link(&real, &moved).unwrap();
        assert!(matches!(
            acquire_registry_authority(&store, false),
            Err(LifecycleError::Conflict(_))
        ));
    }
}
