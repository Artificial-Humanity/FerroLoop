use std::fmt;
use std::path::Path;

use serde_json::Value;

const THREAD_ID_FIELD: &str = "thread_id";
const SESSION_ID_FIELD: &str = "session_id";
const CWD_FIELD: &str = "cwd";

/// Primary thread ID and its fallback in flat Agent Bus records.
pub const LEGACY_ID_FIELDS: [&str; 2] = [THREAD_ID_FIELD, SESSION_ID_FIELD];

/// The old session index emitted the thread name as a discovery hint.
pub const LEGACY_THREAD_NAME_FIELD: &str = "thread_name";

/// Fields accepted inside the tagged legacy route (aside from its kind).
pub const LEGACY_TYPED_FIELDS: &[&str] = &[THREAD_ID_FIELD, CWD_FIELD];

/// PID field accepted in flat legacy route rows.
pub const LEGACY_PID_FIELD: &str = "pid";

/// Optional text fields and discovery hints accepted by the flat Agent Bus reader.
pub const LEGACY_TEXT_FIELDS: &[&str] = &[
    THREAD_ID_FIELD,
    SESSION_ID_FIELD,
    CWD_FIELD,
    "codex_exe",
    "transcript_path",
    "tmux_pane",
    "tmux_target",
    "tmux_session",
];

/// Borrowed Codex thread and working directory evidence for a direct route.
#[derive(Clone, Copy)]
pub struct DirectRouteBinding<'a> {
    thread_id: &'a str,
    cwd: Option<&'a Path>,
}

impl<'a> DirectRouteBinding<'a> {
    pub fn new(thread_id: &'a str, cwd: Option<&'a Path>) -> Self {
        Self { thread_id, cwd }
    }

    /// Decode native fields from a flat record. A present primary ID masks its alias.
    pub fn from_legacy(item: &'a Value) -> Option<Self> {
        let thread_id = item
            .get(THREAD_ID_FIELD)
            .or_else(|| item.get(SESSION_ID_FIELD))?
            .as_str()?;
        let cwd = item.get(CWD_FIELD).and_then(Value::as_str).map(Path::new);
        Some(Self::new(thread_id, cwd))
    }

    pub fn raw_thread_id(self) -> &'a str {
        self.thread_id
    }

    /// Thread ID for collision checks and queue inspection.
    pub fn normalized_thread_id(self) -> Option<&'a str> {
        let id = self.thread_id.trim();
        (!id.is_empty()).then_some(id)
    }

    pub fn session_identity(self) -> Option<(&'static str, &'a str)> {
        self.normalized_thread_id().map(|id| ("codex", id))
    }

    pub fn cwd(self) -> Option<&'a Path> {
        self.cwd
    }
}

impl fmt::Debug for DirectRouteBinding<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DirectRouteBinding([redacted])")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn direct_binding_preserves_raw_id_and_normalizes_session_identity() {
        for (raw, normalized) in [
            (" \tThRead-9 \n", Some("ThRead-9")),
            ("", None),
            ("  ", None),
        ] {
            let binding = DirectRouteBinding::new(raw, None);
            assert_eq!(binding.raw_thread_id(), raw);
            assert_eq!(binding.normalized_thread_id(), normalized);
            assert_eq!(
                binding.session_identity(),
                normalized.map(|id| ("codex", id))
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn direct_binding_borrows_lexical_non_utf8_cwd_and_redacts_debug() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let bytes = b"../private-cwd/./\xff//nested";
        let cwd = Path::new(OsStr::from_bytes(bytes));
        let binding = DirectRouteBinding::new("private-thread", Some(cwd));
        assert_eq!(binding.cwd().unwrap().as_os_str().as_bytes(), bytes);
        assert_eq!(format!("{binding:?}"), "DirectRouteBinding([redacted])");
    }

    #[test]
    fn flat_route_decoder_respects_presence_and_preserves_lexical_text() {
        let row = json!({"thread_id":" raw ", "session_id":"alias", "cwd":"../a/./b"});
        let binding = DirectRouteBinding::from_legacy(&row).unwrap();
        assert_eq!(binding.raw_thread_id(), " raw ");
        assert_eq!(binding.cwd().unwrap().as_os_str(), "../a/./b");

        let row = json!({"session_id":"alias", "cwd":5});
        let binding = DirectRouteBinding::from_legacy(&row).unwrap();
        assert_eq!(binding.raw_thread_id(), "alias");
        assert_eq!(binding.cwd(), None);

        let row = json!({"thread_id":"", "session_id":"alias", "cwd":""});
        let binding = DirectRouteBinding::from_legacy(&row).unwrap();
        assert_eq!(binding.raw_thread_id(), "");
        assert_eq!(binding.cwd(), Some(Path::new("")));

        for primary in [Value::Null, json!(42), json!({})] {
            let row = json!({"thread_id":primary, "session_id":"alias"});
            assert!(DirectRouteBinding::from_legacy(&row).is_none());
        }
        assert!(DirectRouteBinding::from_legacy(&json!({"cwd":"/tmp"})).is_none());
    }
}
