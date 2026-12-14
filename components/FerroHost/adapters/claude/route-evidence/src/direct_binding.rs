use std::fmt;
use std::path::Path;

use serde_json::Value;

const SESSION_ID_FIELD: &str = "session_id";
const SOCKET_PATH_FIELD: &str = "socket_path";
const KEY_PATH_FIELD: &str = "key_path";

/// Fields accepted inside the tagged legacy route (aside from its kind).
pub const LEGACY_TYPED_FIELDS: &[&str] = &[
    SESSION_ID_FIELD,
    LEGACY_PID_FIELD,
    SOCKET_PATH_FIELD,
    KEY_PATH_FIELD,
];

/// PID field accepted in flat legacy route rows.
pub const LEGACY_PID_FIELD: &str = "pid";

/// Text fields emitted by flat Agent Bus Claude rows, including unused migration fields.
pub const LEGACY_TEXT_FIELDS: &[&str] = &[
    SESSION_ID_FIELD,
    SOCKET_PATH_FIELD,
    KEY_PATH_FIELD,
    "cwd",
    "peer_token",
];

/// Borrowed Claude process, session, and messaging path evidence for a direct route.
#[derive(Clone, Copy)]
pub struct DirectRouteBinding<'a> {
    pid: u32,
    session_id: &'a str,
    socket_path: &'a Path,
    key_path: Option<&'a Path>,
}

impl<'a> DirectRouteBinding<'a> {
    pub fn new(
        pid: u32,
        session_id: &'a str,
        socket_path: &'a Path,
        key_path: Option<&'a Path>,
    ) -> Self {
        Self {
            pid,
            session_id,
            socket_path,
            key_path,
        }
    }

    /// Project a historical flat row for recovery. Checked writers validate the original row.
    pub fn from_legacy(item: &'a Value) -> Option<Self> {
        // The historical reader casts a wide PID when recovering a route.
        let pid = item
            .get(LEGACY_PID_FIELD)
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        let session_id = item
            .get(SESSION_ID_FIELD)
            .and_then(Value::as_str)
            .unwrap_or("");
        let socket_path = Path::new(item.get(SOCKET_PATH_FIELD)?.as_str()?);
        let key_path = item
            .get(KEY_PATH_FIELD)
            .and_then(Value::as_str)
            .map(Path::new);
        Some(Self::new(pid, session_id, socket_path, key_path))
    }

    pub fn raw_pid(self) -> u32 {
        self.pid
    }

    /// Process evidence when the route recorded a nonzero PID.
    pub fn route_pid(self) -> Option<u32> {
        (self.pid != 0).then_some(self.pid)
    }

    pub fn raw_session_id(self) -> &'a str {
        self.session_id
    }

    pub fn session_identity(self) -> Option<(&'static str, &'a str)> {
        let id = self.session_id.trim();
        (!id.is_empty()).then_some(("claude", id))
    }

    pub fn socket_path(self) -> &'a Path {
        self.socket_path
    }

    pub fn key_path(self) -> Option<&'a Path> {
        self.key_path
    }
}

impl fmt::Debug for DirectRouteBinding<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DirectRouteBinding([redacted])")
    }
}

/// Parse the numeric stem of a messaging socket path as recorded by the harness.
pub fn messaging_socket_pid(path: &Path) -> Option<u32> {
    path.file_stem()?.to_str()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    #[test]
    fn direct_binding_borrows_non_utf8_paths_and_redacts_debug() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let socket_bytes = b"../private-socket/./\xff//42.sock";
        let key_bytes = b"../private-key/./\xfe//key.json";
        let socket = Path::new(OsStr::from_bytes(socket_bytes));
        let key = Path::new(OsStr::from_bytes(key_bytes));
        let binding = DirectRouteBinding::new(42, " private-session ", socket, Some(key));
        assert_eq!(binding.raw_pid(), 42);
        assert_eq!(binding.route_pid(), Some(42));
        assert_eq!(binding.raw_session_id(), " private-session ");
        assert_eq!(
            binding.session_identity(),
            Some(("claude", "private-session"))
        );
        assert_eq!(binding.socket_path().as_os_str().as_bytes(), socket_bytes);
        assert_eq!(
            binding.key_path().unwrap().as_os_str().as_bytes(),
            key_bytes
        );
        assert_eq!(format!("{binding:?}"), "DirectRouteBinding([redacted])");
    }

    #[test]
    fn flat_route_recovery_uses_legacy_defaults_and_requires_a_text_socket() {
        let row = json!({"pid": 4294967338_u64, "session_id":null, "socket_path":"../run/./sock", "key_path":null});
        let binding = DirectRouteBinding::from_legacy(&row).unwrap();
        assert_eq!(binding.raw_pid(), 42);
        assert_eq!(binding.raw_session_id(), "");
        assert_eq!(binding.session_identity(), None);
        assert_eq!(binding.socket_path().as_os_str(), "../run/./sock");
        assert_eq!(binding.key_path(), None);

        let row = json!({"pid":-1, "session_id":" \t", "socket_path":"", "key_path":""});
        let binding = DirectRouteBinding::from_legacy(&row).unwrap();
        assert_eq!(binding.raw_pid(), 0);
        assert_eq!(binding.route_pid(), None);
        assert_eq!(binding.raw_session_id(), " \t");
        assert_eq!(binding.session_identity(), None);
        assert_eq!(binding.socket_path(), Path::new(""));
        assert_eq!(binding.key_path(), Some(Path::new("")));

        for row in [
            json!({}),
            json!({"socket_path":null}),
            json!({"socket_path":42}),
        ] {
            assert!(DirectRouteBinding::from_legacy(&row).is_none());
        }
    }

    #[test]
    fn messaging_socket_pid_uses_the_untrimmed_numeric_stem_without_an_extension_rule() {
        for (path, expected) in [
            ("../run/./42.socket", Some(42)),
            ("+007", Some(7)),
            ("0.json", Some(0)),
            ("42.extra.socket", None),
            (" 42.socket", None),
            ("4294967296.sock", None),
            ("", None),
        ] {
            assert_eq!(messaging_socket_pid(Path::new(path)), expected);
        }
    }
}
