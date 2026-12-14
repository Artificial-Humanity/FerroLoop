//! Codex transcript paths and route metadata from rollouts and the session index.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

mod direct_binding;
mod filesystem;

pub use direct_binding::{
    DirectRouteBinding, LEGACY_ID_FIELDS, LEGACY_PID_FIELD, LEGACY_TEXT_FIELDS,
    LEGACY_THREAD_NAME_FIELD, LEGACY_TYPED_FIELDS,
};

pub use filesystem::{SessionIndex, read_session_index, rollout_files};

/// Canonical vendor name for a persisted route envelope.
pub const VENDOR_ID: &str = "codex";

const ROLLOUT_PREFIX: &str = "rollout-";

/// Read the hook's thread ID field, preserving presence for non-string values.
pub fn hook_session_field(payload: &Value) -> Option<&Value> {
    payload.get("thread_id")
}

/// Match the Codex hook's case-sensitive marker in a lossy transcript path string.
pub fn hook_transcript_path_matches(path: &str) -> bool {
    has_transcript_path_marker(path)
}

/// Match the case-sensitive Codex marker in a lossy transcript path string.
pub fn has_transcript_path_marker(path: &str) -> bool {
    path.contains(".codex")
}

/// Match the native rollout prefix on a UTF-8 basename, independently of its extension.
pub fn has_rollout_filename(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(ROLLOUT_PREFIX))
}

/// Prefix accepted before a native ID in legacy session lookups.
pub const LEGACY_SESSION_ID_PREFIX: &str = "codex-";

/// Native payload of a persisted Codex route. The envelope carries the thread ID.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedRoutePayload {
    pub cwd: Option<PathBuf>,
}

/// Environment marker naming the Codex sandbox.
pub const SANDBOX_ENV: &str = "CODEX_SANDBOX";

/// Thread ID exported by the Codex harness.
pub const THREAD_ID_ENV: &str = "CODEX_THREAD_ID";

/// Maximum number of rollout head lines considered for route metadata.
pub const ROLLOUT_METADATA_MAX_LINES: usize = 20;

/// Session-index fields usable for route discovery, with their original text preserved.
#[derive(Debug, PartialEq, Eq)]
pub struct SessionIndexRouteRecord {
    pub thread_id: String,
    pub persona: String,
    pub cwd: Option<PathBuf>,
    pub updated_at: Option<String>,
}

/// Return the default session index path with its lexical component joins.
pub fn session_index_path(home: &Path) -> PathBuf {
    home.join(".codex").join("session_index.jsonl")
}

/// Return the default route discovery root with its lexical component joins.
pub fn route_transcript_root(home: &Path) -> PathBuf {
    home.join(".codex").join("sessions")
}

/// Decode a route record from one index line. A present primary field masks its
/// alias even if it has the wrong type. Timestamp and persona policy belong to the caller.
pub fn session_index_route_record(line: &str) -> Option<SessionIndexRouteRecord> {
    let row = serde_json::from_str::<Value>(line).ok()?;
    let thread_id = row.get("id").or_else(|| row.get("thread_id"))?.as_str()?;
    let persona = row
        .get("agentName")
        .or_else(|| row.get("persona"))?
        .as_str()?;
    Some(SessionIndexRouteRecord {
        thread_id: thread_id.to_owned(),
        persona: persona.to_owned(),
        cwd: row.get("cwd").and_then(Value::as_str).map(PathBuf::from),
        updated_at: row
            .get("updated_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// Decode a thread ID and working directory from a caller-provided rollout head.
/// The path supplies only a filename fallback. A subagent marker encountered
/// before both fields are found returns an empty ID and no working directory.
pub fn rollout_route_metadata(path: &Path, head: &str) -> (String, Option<PathBuf>) {
    let mut thread_id = String::new();
    let mut cwd = None;
    for line in head.lines().take(ROLLOUT_METADATA_MAX_LINES) {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if rollout_is_subagent(&row) {
            return (String::new(), None);
        }
        let is_response_item = row.get("type").and_then(Value::as_str) == Some("response_item");
        if thread_id.is_empty()
            && !is_response_item
            && let Some(id) = row
                .pointer("/payload/session_id")
                .or_else(|| row.pointer("/payload/id"))
                .or_else(|| row.get("session_id"))
                .or_else(|| row.get("id"))
                .and_then(Value::as_str)
            && !id.is_empty()
        {
            thread_id = id.to_owned();
        }
        if cwd.is_none()
            && let Some(dir) = row
                .pointer("/payload/cwd")
                .or_else(|| row.get("cwd"))
                .and_then(Value::as_str)
            && !dir.is_empty()
        {
            cwd = Some(PathBuf::from(dir));
        }
        if !thread_id.is_empty() && cwd.is_some() {
            break;
        }
    }
    if thread_id.is_empty() {
        let stem = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if let Some(rest) = stem.strip_prefix(ROLLOUT_PREFIX)
            && let Some(tail) = rest.get(rest.len().saturating_sub(36)..)
            && tail.len() == 36
        {
            thread_id = tail.to_owned();
        } else {
            thread_id = stem.to_owned();
        }
    }
    (thread_id, cwd)
}

fn rollout_is_subagent(row: &Value) -> bool {
    row.pointer("/payload/source/subagent")
        .is_some_and(Value::is_object)
        || row
            .pointer("/payload/thread_source")
            .and_then(Value::as_str)
            == Some("subagent")
        || row.pointer("/payload/parent_thread_id").is_some()
}

/// Return the default Usage discovery root with its legacy lexical spelling.
pub fn usage_transcript_root(home: &Path) -> PathBuf {
    home.join(".codex/sessions")
}

/// Return the trailing filename bytes for Usage to validate as a UUID.
/// Usage keys are inferred from the filename regardless of rollout metadata.
pub fn usage_rollout_uuid_candidate(name: &str) -> Option<&str> {
    if !name.starts_with(ROLLOUT_PREFIX) {
        return None;
    }
    let stem = name.strip_suffix(".jsonl")?;
    stem.get(stem.len().saturating_sub(36)..)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_evidence_keeps_raw_thread_ids_and_lexical_path_matching() {
        let payload = serde_json::json!({"thread_id": null, "threadId": "alias"});
        assert_eq!(hook_session_field(&payload), Some(&Value::Null));
        assert_eq!(
            hook_session_field(&serde_json::json!({"threadId": "alias"})),
            None
        );
        assert!(hook_transcript_path_matches("rollout.codex-copy.jsonl"));
        assert!(!hook_transcript_path_matches("rollout.CODEX-copy.jsonl"));
    }

    #[test]
    fn session_index_route_record_preserves_first_present_native_fields() {
        let primary = r#"{"id":" id ","thread_id":"alias","agentName":" name ","persona":"alias","cwd":" ./raw ","updated_at":" raw time "}"#;
        assert_eq!(
            session_index_route_record(primary),
            Some(SessionIndexRouteRecord {
                thread_id: " id ".into(),
                persona: " name ".into(),
                cwd: Some(PathBuf::from(" ./raw ")),
                updated_at: Some(" raw time ".into()),
            })
        );
        assert_eq!(
            session_index_route_record(
                r#"{"thread_id":"","persona":"","cwd":9,"updated_at":null}"#
            ),
            Some(SessionIndexRouteRecord {
                thread_id: String::new(),
                persona: String::new(),
                cwd: None,
                updated_at: None,
            })
        );
        for line in [
            r#"{"id":null,"thread_id":"alias","agentName":"name"}"#,
            r#"{"id":1,"thread_id":"alias","agentName":"name"}"#,
            r#"{"id":"id","agentName":null,"persona":"alias"}"#,
            r#"{"id":"id","agentName":1,"persona":"alias"}"#,
            r#"{"id":"id","thread_name":"human title"}"#,
            r#"{"id":"id"#,
            r#"["id","name"]"#,
        ] {
            assert_eq!(session_index_route_record(line), None, "{line}");
        }
    }

    #[test]
    fn session_index_and_route_paths_keep_lexical_component_joins() {
        let home = Path::new("relative/../home");
        assert_eq!(
            session_index_path(home).as_os_str(),
            home.join(".codex").join("session_index.jsonl").as_os_str(),
        );
        assert_eq!(
            route_transcript_root(home).as_os_str(),
            home.join(".codex").join("sessions").as_os_str(),
        );
    }

    #[test]
    fn rollout_route_metadata_uses_only_the_first_twenty_lines() {
        let mut head = "\n".repeat(19);
        head.push_str(
            "{\"session_id\":\"twentieth\"}\n{\"payload\":{\"parent_thread_id\":null}}\n",
        );
        assert_eq!(
            rollout_route_metadata(Path::new("fallback.jsonl"), &head),
            ("twentieth".into(), None)
        );
    }

    #[test]
    fn usage_rollout_candidate_keeps_case_and_checks_the_byte_boundary() {
        for (name, candidate) in [
            (
                "rollout-extra-ABCDEF01-2345-4678-8ABC-DEF012345678.jsonl",
                Some("ABCDEF01-2345-4678-8ABC-DEF012345678"),
            ),
            ("rollout-short.jsonl", Some("rollout-short")),
            ("rollout-é12345678901234567890123456789012345.jsonl", None),
            ("other-ABCDEF01-2345-4678-8ABC-DEF012345678.jsonl", None),
            ("rollout-ABCDEF01-2345-4678-8ABC-DEF012345678.JSONL", None),
        ] {
            assert_eq!(usage_rollout_uuid_candidate(name), candidate);
        }
    }
}
