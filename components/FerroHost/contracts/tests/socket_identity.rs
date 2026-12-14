//! `VendorDaemonLaunchEvidence::socket_identity` on a real Unix socket (#635).
//!
//! The Codex launch preflight reads the identity before and after it connects and keeps it only
//! when the two readings are equal. These tests pin what the identity holds: device, inode,
//! ctime seconds and ctime nanoseconds, in that order. The nanoseconds are a separate field and
//! the comparison is tuple equality, so a change to the socket's ctime nanoseconds alone gives a
//! different identity.
#![cfg(unix)]

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ferrohost_contracts::VendorDaemonLaunchEvidence;

/// A fresh directory under the system temporary directory, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("fh-sockid-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn socket_identity_is_dev_ino_ctime_and_ctime_nsec_in_that_order() {
    let dir = TempDir::new("order");
    let socket = dir.0.join("d.sock");
    let _listener = UnixListener::bind(&socket).unwrap();

    let metadata = std::fs::metadata(&socket).unwrap();
    assert_eq!(
        VendorDaemonLaunchEvidence::socket_identity(&socket),
        Some((
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ))
    );

    // A regular file and a missing path have no identity.
    let file = dir.0.join("plain");
    std::fs::write(&file, b"").unwrap();
    assert_eq!(VendorDaemonLaunchEvidence::socket_identity(&file), None);
    assert_eq!(
        VendorDaemonLaunchEvidence::socket_identity(&dir.0.join("missing.sock")),
        None
    );
}

#[test]
fn a_ctime_change_on_the_same_socket_changes_the_identity() {
    let dir = TempDir::new("ctime");
    let socket = dir.0.join("d.sock");
    let _listener = UnixListener::bind(&socket).unwrap();
    let before = VendorDaemonLaunchEvidence::socket_identity(&socket).unwrap();

    // chmod changes only the inode change time. On a file system with coarse (for example
    // whole-second) timestamps a chmod in the same tick leaves ctime unchanged, so chmod and
    // re-stat until ctime moves, for at most about 3 s.
    let deadline = Instant::now() + Duration::from_secs(3);
    let after = loop {
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(mode ^ 0o004)).unwrap();
        let after = VendorDaemonLaunchEvidence::socket_identity(&socket).unwrap();
        if (after.2, after.3) != (before.2, before.3) || Instant::now() >= deadline {
            break after;
        }
        std::thread::sleep(Duration::from_millis(50));
    };

    assert_eq!(
        (after.0, after.1),
        (before.0, before.1),
        "same device and inode"
    );
    assert!(
        (after.2, after.3) > (before.2, before.3),
        "{before:?} -> {after:?}"
    );
    assert_ne!(after, before);
}
