//! Wire selection and caller budgets for the local Codex control socket.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ferrohost_codex_app_server_client as client;
use serde::{Deserialize, Serialize};

pub use client::{
    CODEX_QUEUE_LIST_LIMIT, CodexQueueInspection, CodexSteerAck, CodexSteerError,
    CodexSteerRefusalReason, CodexSteerStage, MIN_CODEX_QUEUE_RPC_VERSION, parse_uuid_v7_unix_ms,
};

/// Overall budget for one compaction request (connect through the `thread/compact/start` reply).
pub(crate) const COMPACT_TIMEOUT: Duration = Duration::from_secs(10);
/// Overall budget for active-turn socket connect, preflight, and acknowledgment.
pub(crate) const STEER_TIMEOUT: Duration = Duration::from_secs(10);
/// Connect, handshake, `initialize`, and `thread/queue/list` budget per control socket session.
pub const CODEX_QUEUE_INSPECT_TIMEOUT: Duration = Duration::from_millis(750);

/// The control socket, relative to the Codex home directory.
const SOCKET_REL: &str = "app-server-control/app-server-control.sock";

/// Where `/compact` goes. `Ok(None)` means "use `codex queue`" (the `FL_WIRE_CODEX_BIN` test
/// override is set and there is no control-socket override). Empty values count as unset,
/// except `codex_bin`, which is "set" whenever present (as the queue path treats it).
pub(crate) fn resolve_control_socket(
    sock_override: Option<&OsStr>,
    codex_bin: Option<&OsStr>,
    codex_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<Option<PathBuf>, String> {
    fn non_empty(v: Option<&OsStr>) -> Option<&OsStr> {
        v.filter(|s| !s.is_empty())
    }
    if let Some(sock) = non_empty(sock_override) {
        return Ok(Some(PathBuf::from(sock)));
    }
    if codex_bin.is_some() {
        return Ok(None);
    }
    if let Some(dir) = non_empty(codex_home) {
        let dir = Path::new(dir);
        // A relative path would resolve against the daemon's working directory, not Codex's.
        if !dir.is_absolute() {
            return Err(format!(
                "CODEX_HOME must be an absolute path, got `{}`",
                dir.display()
            ));
        }
        return Ok(Some(dir.join(SOCKET_REL)));
    }
    if let Some(dir) = non_empty(home) {
        return Ok(Some(PathBuf::from(dir).join(".codex").join(SOCKET_REL)));
    }
    Err("cannot locate the Codex app-server control socket: \
         set FL_WIRE_CODEX_CONTROL_SOCK, CODEX_HOME or HOME"
        .to_string())
}

/// Display-only Codex queue visibility snapshot for one registered persona route.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexRouteQueueStatus {
    pub persona: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub queue: CodexQueueInspection,
}

pub(crate) fn compact_thread(
    sock: &Path,
    thread_id: &str,
    timeout: Duration,
) -> Result<(), String> {
    client::compact_thread(sock, thread_id, timeout, check_socket)
}

pub(crate) fn inspect_thread_queues(
    sock: &Path,
    thread_ids: &[&str],
    now_ms: u64,
    timeout: Duration,
) -> Vec<CodexQueueInspection> {
    client::inspect_thread_queues(sock, thread_ids, now_ms, timeout, check_socket)
}

pub(crate) fn steer_active_turn(
    sock: &Path,
    thread_id: &str,
    text: &str,
    timeout: Duration,
) -> Result<CodexSteerAck, CodexSteerError> {
    client::steer_active_turn(sock, thread_id, text, timeout, check_socket)
}

// Preserve Wire's fixture isolation at the transport's existing pre-connect boundary.
#[cfg(feature = "wire-test-isolation")]
fn check_socket(sock: &Path) -> io::Result<()> {
    crate::test_isolation::ensure_socket(sock)
}

#[cfg(not(feature = "wire-test-isolation"))]
fn check_socket(_: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
pub(crate) mod fake_server {
    use super::*;
    use client::fake_server::{Received, ServerConn, serve};
    use std::thread::JoinHandle;

    /// Bind `dir/codex.sock` and run `script` against the first connection on a thread. The
    /// handle yields every client frame the server read.
    pub(crate) fn spawn(
        dir: &Path,
        script: impl FnOnce(&mut ServerConn) + Send + 'static,
    ) -> (PathBuf, JoinHandle<Vec<Received>>) {
        let sock = dir.join("codex.sock");
        let handle = spawn_at(&sock, script);
        (sock, handle)
    }

    /// Bind `sock` (creating parent directories if needed) and run `script` against the first
    /// connection on a thread.
    pub(crate) fn spawn_at(
        sock: &Path,
        script: impl FnOnce(&mut ServerConn) + Send + 'static,
    ) -> JoinHandle<Vec<Received>> {
        if let Some(parent) = sock.parent() {
            std::fs::create_dir_all(parent).expect("create fake control socket parent");
        }
        let listener =
            crate::test_isolation::bind_unix_fixture(sock).expect("bind fake control socket");
        serve(listener, script)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use tempfile::TempDir;

    const SHORT: Duration = Duration::from_secs(10);

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    #[test]
    fn socket_resolution_order() {
        let sock = os("/run/x.sock");
        let bin = os("/bin/fake-codex");
        let ch = os("/codex-home");
        let home = os("/home/u");
        let r = |s: Option<&OsString>,
                 b: Option<&OsString>,
                 c: Option<&OsString>,
                 h: Option<&OsString>| {
            resolve_control_socket(
                s.map(OsString::as_os_str),
                b.map(OsString::as_os_str),
                c.map(OsString::as_os_str),
                h.map(OsString::as_os_str),
            )
        };
        // 1: the override wins over everything.
        assert_eq!(
            r(Some(&sock), Some(&bin), Some(&ch), Some(&home)),
            Ok(Some(PathBuf::from("/run/x.sock")))
        );
        // 2: a fake-binary override with no socket override keeps the queue path.
        assert_eq!(r(None, Some(&bin), Some(&ch), Some(&home)), Ok(None));
        assert_eq!(
            r(Some(&os("")), Some(&bin), Some(&ch), Some(&home)),
            Ok(None)
        );
        // 3: CODEX_HOME.
        assert_eq!(
            r(None, None, Some(&ch), Some(&home)),
            Ok(Some(PathBuf::from(
                "/codex-home/app-server-control/app-server-control.sock"
            )))
        );
        // 4: HOME/.codex, also when CODEX_HOME is empty.
        let expected = Ok(Some(PathBuf::from(
            "/home/u/.codex/app-server-control/app-server-control.sock",
        )));
        assert_eq!(r(None, None, None, Some(&home)), expected);
        assert_eq!(r(None, None, Some(&os("")), Some(&home)), expected);
        assert_eq!(r(Some(&os("")), None, None, Some(&home)), expected);
        // A relative CODEX_HOME is refused, not resolved against the daemon's cwd.
        let err = r(None, None, Some(&os("rel/codex")), Some(&home)).unwrap_err();
        assert!(
            err.contains("CODEX_HOME") && err.contains("absolute"),
            "{err}"
        );
        // ... but an override still wins over it.
        assert_eq!(
            r(Some(&sock), None, Some(&os("rel")), Some(&home)),
            Ok(Some(PathBuf::from("/run/x.sock")))
        );
        // Nothing to go on.
        assert!(r(None, None, None, None).unwrap_err().contains("HOME"));
        assert!(r(None, None, Some(&os("")), Some(&os(""))).is_err());
    }

    #[test]
    fn missing_socket_is_a_clear_error() {
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("absent.sock");
        let unregistered = compact_thread(&sock, "t", SHORT).unwrap_err();
        assert!(
            unregistered.contains("unregistered wire test socket"),
            "{unregistered}"
        );
        // Retain registration for a closed fixture socket so the connection
        // reaches the offline error path without contacting any live service.
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let _fixture = crate::test_isolation::register_unix_socket(&sock).unwrap();
        drop(listener);
        let err = compact_thread(&sock, "t", SHORT).unwrap_err();
        assert!(
            err.contains("cannot connect") && err.contains("absent.sock"),
            "{err}"
        );
    }

    #[test]
    fn socket_admission_preserves_steering_and_queue_refusals() {
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("unregistered.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();

        let queue = inspect_thread_queues(&sock, &[" ", "thread-1"], 0, SHORT);
        assert_eq!(
            queue,
            [
                CodexQueueInspection::unknown("Codex route has no thread_id", None),
                CodexQueueInspection::unknown(
                    format!(
                        "cannot connect to Codex app-server control socket ({})",
                        io::ErrorKind::PermissionDenied
                    ),
                    None
                ),
            ],
        );
        assert_eq!(
            steer_active_turn(&sock, "thread-1", "hello", SHORT),
            Err(CodexSteerError::Refused {
                stage: CodexSteerStage::Connect,
                reason: CodexSteerRefusalReason::Transport,
                message: format!(
                    "cannot connect to the Codex app-server control socket {}: unregistered wire test socket",
                    sock.display()
                ),
            }),
        );
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
}
