//! Test-only rendezvous shared by the two inherited-descriptor scheduler fixtures.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use fl_core::ids::{RevisionId, seq_iri};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const DEADLINE: Duration = Duration::from_secs(20);
pub const STORE_PATH: &str = "workspace.fls";
pub const OWNER_PATH: &str = "owner.sock";
pub const OWNER_RENDEZVOUS: &str = "owner.address";
pub const SINK_PATH: &str = "native.log";
pub const PERSONA: &str = "dependent-worker";
pub const NATIVE_THREAD: &str = "018fc001-0000-7000-8000-000000000002";
pub const HEAD: u64 = 110;
pub const FIRST: u64 = 120;
pub const SECOND: u64 = 130;

pub fn term() -> RevisionId {
    RevisionId(seq_iri(145))
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Positive,
    LostClaimReply,
    AckBeforeSink,
    RouteBeforeSink,
    RuntimeBeforeSink,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    phase: String,
    mode: Mode,
}

pub struct Control {
    stream: BufReader<UnixStream>,
    scheduler_fd: RawFd,
}

fn descriptor(name: &str) -> RawFd {
    let fd = std::env::var(name).unwrap().parse::<RawFd>().unwrap();
    assert!(fd >= 3);
    fd
}

fn make_cloexec(fd: RawFd) {
    // SAFETY: the supervisor supplied the open child-side descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    assert!(flags >= 0);
    // SAFETY: the same descriptor is still open and unshared inside this fixture.
    assert_eq!(
        unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) },
        0
    );
}

/// Adopt the descriptors immediately on entry to a supervised fixture child.
///
/// # Safety
/// Each environment variable must name the corresponding open socket inherited
/// from the supervisor. Both descriptors must be unowned inside this process.
pub unsafe fn inherited() -> (OwnedFd, Control) {
    let scheduler_fd = descriptor("FL_TEST_SCHEDULER_FD");
    let control_fd = descriptor("FL_TEST_SCHEDULER_CONTROL_FD");
    assert_ne!(scheduler_fd, control_fd);
    make_cloexec(scheduler_fd);
    make_cloexec(control_fd);
    // SAFETY: the test entrypoint adopts both distinct inherited descriptors exactly once.
    let (scheduler, control) = unsafe {
        (
            OwnedFd::from_raw_fd(scheduler_fd),
            OwnedFd::from_raw_fd(control_fd),
        )
    };
    let control = UnixStream::from(control);
    assert!(control.local_addr().unwrap().is_unnamed());
    assert!(control.peer_addr().unwrap().is_unnamed());
    control.set_read_timeout(Some(DEADLINE)).unwrap();
    control.set_write_timeout(Some(DEADLINE)).unwrap();
    (
        scheduler,
        Control {
            stream: BufReader::new(control),
            scheduler_fd,
        },
    )
}

impl Control {
    pub fn ready(&mut self) -> Mode {
        self.report(json!({
            "phase": "ready",
            "pid": std::process::id(),
            "scheduler_fd": self.scheduler_fd,
        }));
        let mut line = Vec::new();
        self.stream
            .by_ref()
            .take(4096)
            .read_until(b'\n', &mut line)
            .unwrap();
        assert_eq!(line.last(), Some(&b'\n'));
        let start: Start = serde_json::from_slice(&line).unwrap();
        assert_eq!(start.phase, "start");
        start.mode
    }

    pub fn report(&mut self, value: Value) {
        let mut line = serde_json::to_vec(&value).unwrap();
        assert!(line.len() < 4096);
        line.push(b'\n');
        self.stream.get_mut().write_all(&line).unwrap();
    }
}
