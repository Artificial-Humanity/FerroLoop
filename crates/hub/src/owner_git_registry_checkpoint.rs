//! Persist the lowest admissible branch tip before applying any registry events.
//!
//! After a crash, replaying the same tip or a descendant is safe because the
//! store checks accepted events by ID and applies the batch in one transaction.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

const STATE_DIR: &str = "/var/lib/ferroloop/registry-sync";
const OID_BYTES: usize = 40;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum CheckpointError {
    #[error("an Owner Git registry import is already running for this store")]
    Busy,
    #[error("the Owner Git registry checkpoint directory or file is unavailable or unsafe")]
    Unavailable,
}

pub(crate) struct Checkpoint {
    path: PathBuf,
    dir: File,
    lock: File,
}

impl Drop for Checkpoint {
    fn drop(&mut self) {
        // A concurrent child may briefly inherit the descriptor until exec.
        // Release the lock now, independently of its last file reference.
        let _ = self.lock.unlock();
    }
}

impl Checkpoint {
    pub(crate) fn open(store: &Path, source: [&str; 3]) -> Result<Self, CheckpointError> {
        let directory = Path::new(STATE_DIR);
        // The system administrator controls every ancestor. Check them from
        // the root down so an untrusted user cannot redirect later lookups.
        let mut ancestors: Vec<_> = directory.ancestors().skip(1).collect();
        ancestors.reverse();
        for parent in ancestors {
            let meta = fs::symlink_metadata(parent).map_err(unavailable)?;
            if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
                return Err(CheckpointError::Unavailable);
            }
        }
        Self::open_at(directory, store, source)
    }

    fn open_at(directory: &Path, store: &Path, source: [&str; 3]) -> Result<Self, CheckpointError> {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(directory)
            .map_err(unavailable)?;
        let uid = unsafe { libc::geteuid() };
        let meta = dir.metadata().map_err(unavailable)?;
        if meta.uid() != uid || meta.mode() & 0o7777 != 0o700 {
            return Err(CheckpointError::Unavailable);
        }
        let store_key = digest([store.as_os_str().as_encoded_bytes()]);
        let lock =
            open_private(directory.join(format!("{store_key}.lock")), true).map_err(unavailable)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(CheckpointError::Busy),
            Err(TryLockError::Error(error)) => return Err(unavailable(error)),
        }
        let source_key = digest(source.map(str::as_bytes));
        let path = directory.join(format!("{store_key}-{source_key}.oid"));
        Ok(Self { path, dir, lock })
    }

    pub(crate) fn floor(&self) -> Result<Option<String>, CheckpointError> {
        let file = match open_private(&self.path, false) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unavailable(error)),
        };
        let mut oid = String::new();
        file.take((OID_BYTES + 2) as u64)
            .read_to_string(&mut oid)
            .map_err(unavailable)?;
        let Some(oid) = oid.strip_suffix('\n').filter(|value| valid_oid(value)) else {
            return Err(CheckpointError::Unavailable);
        };
        Ok(Some(oid.to_owned()))
    }

    pub(crate) fn advance(&self, verified_tip: &str) -> Result<(), CheckpointError> {
        self.advance_with_sync(verified_tip, File::sync_all)
    }

    fn advance_with_sync(
        &self,
        verified_tip: &str,
        sync_directory: impl FnOnce(&File) -> io::Result<()>,
    ) -> Result<(), CheckpointError> {
        if !valid_oid(verified_tip) {
            return Err(CheckpointError::Unavailable);
        }
        let directory = self.path.parent().ok_or(CheckpointError::Unavailable)?;
        let mut staged = tempfile::NamedTempFile::new_in(directory).map_err(unavailable)?;
        writeln!(staged, "{verified_tip}").map_err(unavailable)?;
        staged.as_file().sync_all().map_err(unavailable)?;
        staged
            .persist(&self.path)
            .map_err(|error| unavailable(error.error))?;
        sync_directory(&self.dir).map_err(unavailable)
    }
}

fn open_private(path: impl AsRef<Path>, create: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(create)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
    {
        return Err(io::Error::other("requires a private checkpoint inode"));
    }
    Ok(file)
}

fn valid_oid(oid: &str) -> bool {
    oid.len() == OID_BYTES
        && oid
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn digest<const N: usize>(parts: [&[u8]; N]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    format!("{:x}", hash.finalize())
}

fn unavailable(_error: io::Error) -> CheckpointError {
    CheckpointError::Unavailable
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const SOURCE: [&str; 3] = ["ssh://git@example.com/repo", "refs/heads/registry", OID];
    const OID: &str = "0123456789abcdef0123456789abcdef01234567";

    fn tempdir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    #[test]
    fn serializes_imports_for_one_store_and_pins_each_designation() {
        let dir = tempdir();
        let store = Path::new("/workspace.fls");
        let first = Checkpoint::open_at(dir.path(), store, SOURCE).unwrap();
        assert_eq!(first.floor().unwrap(), None);
        first.advance(OID).unwrap();
        let mut other = SOURCE;
        other[1] = "refs/heads/another";
        assert!(matches!(
            Checkpoint::open_at(dir.path(), store, other),
            Err(CheckpointError::Busy),
        ));
        assert!(Checkpoint::open_at(dir.path(), Path::new("/another.fls"), SOURCE).is_ok());
        drop(first);
        let other_checkpoint = Checkpoint::open_at(dir.path(), store, other).unwrap();
        assert_eq!(other_checkpoint.floor().unwrap(), None);
        drop(other_checkpoint);
        let first = Checkpoint::open_at(dir.path(), store, SOURCE).unwrap();
        assert_eq!(first.floor().unwrap().as_deref(), Some(OID));
    }

    #[test]
    fn fails_closed_on_a_symlink_or_malformed_floor() {
        let dir = tempdir();
        let checkpoint =
            Checkpoint::open_at(dir.path(), Path::new("/workspace.fls"), SOURCE).unwrap();
        symlink(dir.path().join("missing"), &checkpoint.path).unwrap();
        assert_eq!(checkpoint.floor(), Err(CheckpointError::Unavailable));
        fs::remove_file(&checkpoint.path).unwrap();
        checkpoint.advance(OID).unwrap();
        fs::write(&checkpoint.path, format!("{OID}\nextra")).unwrap();
        assert_eq!(checkpoint.floor(), Err(CheckpointError::Unavailable));
    }

    #[test]
    fn equal_tip_retry_syncs_snapshot_after_a_visible_rename_failed_durability() {
        let dir = tempdir();
        let checkpoint =
            Checkpoint::open_at(dir.path(), Path::new("/workspace.fls"), SOURCE).unwrap();
        assert_eq!(
            checkpoint.advance_with_sync(OID, |_| Err(io::Error::other("fsync failed"))),
            Err(CheckpointError::Unavailable)
        );
        assert_eq!(checkpoint.floor().unwrap().as_deref(), Some(OID));
        let mut synced = false;
        checkpoint
            .advance_with_sync(OID, |directory| {
                directory.sync_all()?;
                synced = true;
                Ok(())
            })
            .unwrap();
        assert!(synced);
    }
}
