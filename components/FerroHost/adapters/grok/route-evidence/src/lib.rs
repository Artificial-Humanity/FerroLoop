//! Native Grok transcript and terminal route evidence.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

mod filesystem;
mod headless_wire;
mod terminal_prompt;

pub use filesystem::{
    RouteCandidate, find_session_transcript, flat_file_is_headless, read_active_sessions,
    read_session_summary, route_candidates, route_directory_id, session_directories,
    session_is_headless, session_summary_path, summary_is_headless,
};
pub use terminal_prompt::{
    GrokTerminalPromptRoute, ordered_terminal_targets, terminal_prompt_envelope,
};

/// Canonical vendor name for Grok routes.
pub const VENDOR_ID: &str = "grok";

/// Return the raw tmux session name as a persona candidate for an exact Grok window.
pub fn tmux_persona_candidate<'a>(session: &'a str, window: &str) -> Option<&'a str> {
    (window == VENDOR_ID).then_some(session)
}

/// Format Grok's legacy tmux target, uppercasing only an initial ASCII letter.
pub fn default_tmux_target(persona: &str) -> String {
    let mut session = persona.to_owned();
    if let Some(first) = session.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    format!("{session}:{VENDOR_ID}")
}

/// Prefix accepted before a native ID in legacy session lookups.
pub const LEGACY_SESSION_ID_PREFIX: &str = "grok-";

const SESSION_ID_FIELD: &str = "session_id";
const SESSION_ID_ALIAS: &str = "sessionId";
const CWD_FIELD: &str = "cwd";
const TMUX_TARGET_FIELD: &str = "tmux_target";
const TMUX_PANE_FIELD: &str = "tmux_pane";

/// Primary session ID and its alias in flat legacy rows.
pub const LEGACY_ID_FIELDS: [&str; 2] = [SESSION_ID_FIELD, SESSION_ID_ALIAS];

/// PID field accepted in flat legacy route rows.
pub const LEGACY_PID_FIELD: &str = "pid";

/// Text fields accepted in flat legacy route rows, including unused discovery hints.
pub const LEGACY_TEXT_FIELDS: &[&str] = &[
    SESSION_ID_FIELD,
    SESSION_ID_ALIAS,
    CWD_FIELD,
    TMUX_TARGET_FIELD,
    TMUX_PANE_FIELD,
    "grok_exe",
    "transcript_path",
    "tmux_session",
];

/// Fields accepted inside the tagged legacy route (aside from its kind).
pub const LEGACY_TYPED_FIELDS: &[&str] = &[
    SESSION_ID_FIELD,
    CWD_FIELD,
    TMUX_TARGET_FIELD,
    TMUX_PANE_FIELD,
];

/// Persisted terminal binding, including the working directory outside the prompt projection.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedRoutePayload {
    pub cwd: Option<PathBuf>,
    pub tmux_target: Option<String>,
    pub tmux_pane: Option<String>,
}

impl PersistedRoutePayload {
    /// Decode historical flat route evidence. A present primary ID masks its alias.
    pub fn from_legacy(item: &Value) -> Option<(&str, Self)> {
        let session_id = item
            .get(SESSION_ID_FIELD)
            .or_else(|| item.get(SESSION_ID_ALIAS))?
            .as_str()?;
        let tmux_hint = |field| {
            item.get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|hint| !hint.is_empty())
                .map(ToOwned::to_owned)
        };
        Some((
            session_id,
            Self {
                cwd: item
                    .get(CWD_FIELD)
                    .and_then(Value::as_str)
                    .map(PathBuf::from),
                tmux_target: tmux_hint(TMUX_TARGET_FIELD),
                tmux_pane: tmux_hint(TMUX_PANE_FIELD),
            },
        ))
    }
}

/// Session ID exported by the Grok harness.
pub const SESSION_ID_ENV: &str = "GROK_SESSION_ID";

/// Hook event name exported by the Grok harness for lifecycle hook invocations.
pub const HOOK_EVENT_ENV: &str = "GROK_HOOK_EVENT";

/// Read the native hook event field, preserving presence for non-string values.
pub fn hook_event_field(payload: &Value) -> Option<&Value> {
    payload.get("hookEventName")
}

/// Read the hook's session ID field, preserving presence for non-string values.
pub fn hook_session_field(payload: &Value) -> Option<&Value> {
    payload.get("sessionId")
}

/// Match the Grok hook's case-sensitive marker in a lossy transcript path string.
pub fn hook_transcript_path_matches(path: &str) -> bool {
    has_transcript_path_marker(path)
}

/// Match the case-sensitive Grok marker in a lossy transcript path string.
pub fn has_transcript_path_marker(path: &str) -> bool {
    path.contains(".grok")
}

const CHAT_HISTORY_TRANSCRIPT: &str = "chat_history.jsonl";

/// Return the default Grok sessions root with native path separators.
pub fn default_sessions_root(home: &Path) -> PathBuf {
    home.join(".grok").join("sessions")
}

/// Return the active-session file path without accessing the filesystem.
pub fn active_sessions_path(home: &Path) -> PathBuf {
    home.join(".grok").join("active_sessions.json")
}

/// One native active-session row, including rows without a usable session ID.
pub struct ActiveSessionRecord(Value);

impl ActiveSessionRecord {
    /// Read the native PID, retaining the historical narrowing cast and zero fallback.
    pub fn pid(&self) -> u32 {
        self.0.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32
    }

    /// Read the first present session ID field, even when it shadows a usable alias.
    pub fn session_id(&self) -> Option<&str> {
        self.0
            .get("session_id")
            .or_else(|| self.0.get("sessionId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
    }

    /// Read the trimmed working directory without normalizing its path components.
    pub fn cwd(&self) -> Option<&Path> {
        self.0
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(Path::new)
    }
}

/// Parse the native JSON array, preserving row order and invalid rows for caller selection.
pub fn parse_active_sessions(raw: &str) -> serde_json::Result<Vec<ActiveSessionRecord>> {
    let rows: Vec<Value> = serde_json::from_str(raw)?;
    Ok(rows.into_iter().map(ActiveSessionRecord).collect())
}

/// Return the history path inside a caller-selected session directory.
pub fn session_history_path(session_dir: &Path) -> PathBuf {
    session_dir.join(CHAT_HISTORY_TRANSCRIPT)
}

/// Return the flat JSONL path for a session under the supplied root.
pub fn flat_transcript_path(sessions_root: &Path, session_id: &str) -> PathBuf {
    sessions_root.join(format!("{session_id}.jsonl"))
}

/// Match the exact basename of a directory-backed Grok history.
pub fn is_session_history(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()) == Some(CHAT_HISTORY_TRANSCRIPT)
}

/// Return the default Usage discovery root with its legacy lexical spelling.
pub fn usage_transcript_root(home: &Path) -> PathBuf {
    home.join(".grok/sessions")
}

/// Read the raw stem of a flat Usage transcript. The caller selects direct children.
pub fn usage_flat_transcript_stem(path: &Path) -> Option<&str> {
    if !path.file_name()?.to_str()?.ends_with(".jsonl") {
        return None;
    }
    path.file_stem()?.to_str()
}

/// Read the raw parent ID of an exact native history filename at any depth.
pub fn usage_directory_transcript_session_id(path: &Path) -> Option<&str> {
    if !is_session_history(path) {
        return None;
    }
    path.parent()?.file_name()?.to_str()
}

/// Read the headless marker in a summary record or the metadata of a flat session.
pub fn is_headless_record(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw).is_ok_and(|record| {
        ["/session_kind", "/info/session_kind", "/sessionKind"]
            .iter()
            .filter_map(|pointer| record.pointer(pointer).and_then(Value::as_str))
            .any(|kind| kind.trim().eq_ignore_ascii_case("headless"))
    })
}

/// Native fields of a session summary before the caller validates or uses them.
pub struct SummaryMetadata<'a> {
    pub session_id: Option<&'a str>,
    pub cwd: Option<&'a Path>,
    pub updated_at: Option<&'a str>,
}

/// Select the first present key for each summary field, even when its value is unusable.
pub fn summary_metadata(summary: &Value) -> SummaryMetadata<'_> {
    let session_id = summary
        .pointer("/info/id")
        .or_else(|| summary.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let cwd = summary
        .pointer("/info/cwd")
        .or_else(|| summary.get("cwd"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(Path::new);
    let updated_at = summary
        .get("updated_at")
        .or_else(|| summary.get("last_active_at"))
        .or_else(|| summary.get("created_at"))
        .and_then(Value::as_str);
    SummaryMetadata {
        session_id,
        cwd,
        updated_at,
    }
}

/// Candidate persona names from Grok's summary and title fields, in evidence order.
pub fn summary_persona_candidates(summary: &Value) -> impl Iterator<Item = &str> {
    ["session_summary", "generated_title", "last_turn_summary"]
        .into_iter()
        .filter_map(|field| {
            let text = summary.get(field)?.as_str()?.trim();
            let end = text
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(text.len());
            let (first_word, rest) = text.split_at(end);
            if !first_word
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase())
            {
                return None;
            }
            let rest = rest.to_ascii_lowercase();
            (rest.starts_with(" registers ")
                || rest.starts_with(" registered")
                || rest.starts_with(" online"))
            .then_some(first_word)
        })
}

/// Whether the first system record in the supplied transcript window marks a subagent.
///
/// The caller chooses the scan window and projects the record into its existing text form.
pub fn first_system_message_is_subagent<'a>(
    lines: impl Iterator<Item = &'a str>,
    row_text: impl FnOnce(&Value) -> Option<String>,
) -> bool {
    let first_system_row = lines
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .find(|row| {
            let kind = row
                .get("type")
                .and_then(Value::as_str)
                .or_else(|| row.get("role").and_then(Value::as_str));
            matches!(kind, Some("system" | "SYSTEM"))
        });
    first_system_row
        .and_then(|row| row_text(&row))
        .is_some_and(|content| content.contains("You are a Grok Build subagent"))
}

/// Match the native CLI variant prefix, with or without a suffix.
pub fn is_cli_variant_basename(basename: &str) -> bool {
    basename.starts_with("grok-")
}

/// Parse Grok flat-transcript identity from a caller-bounded head.
/// The last usable ID and first usable working directory keep their lexical spelling.
pub fn transcript_route_metadata(head: &str, fallback_stem: &str) -> (String, Option<PathBuf>) {
    let mut session_id = fallback_stem.to_owned();
    let mut cwd = None;
    for line in head.lines() {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(id) = row
            .get("session_id")
            .or_else(|| row.get("sessionId"))
            .or_else(|| row.get("id"))
            .and_then(Value::as_str)
            && !id.is_empty()
        {
            session_id = id.to_owned();
        }
        if cwd.is_none()
            && let Some(dir) = row.get("cwd").and_then(Value::as_str)
            && !dir.is_empty()
        {
            cwd = Some(PathBuf::from(dir));
        }
    }
    (session_id, cwd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmux_persona_candidate_requires_an_exact_window_and_preserves_the_session() {
        for (session, window, expected) in [
            ("  Ada-Old  ", "grok", Some("  Ada-Old  ")),
            ("GroK", "grok", Some("GroK")),
            ("", "grok", Some("")),
            ("grok", "grok", Some("grok")),
            ("Ada", "Grok", None),
            ("Ada", "grok ", None),
            ("Ada", "grok-copy", None),
            ("grok", "Ada", None),
        ] {
            assert_eq!(tmux_persona_candidate(session, window), expected);
        }
    }

    #[test]
    fn default_tmux_target_preserves_legacy_spelling() {
        for (persona, expected) in [
            ("", ":grok"),
            (" ada ", " ada :grok"),
            ("aDa", "ADa:grok"),
            ("éloise", "éloise:grok"),
            ("aé", "Aé:grok"),
        ] {
            assert_eq!(default_tmux_target(persona), expected);
        }
    }

    #[test]
    fn transcript_route_metadata_keeps_first_present_aliases_and_lexical_fields() {
        for row in [
            r#"{"session_id":null,"sessionId":"alias","id":"other","cwd":false}"#,
            r#"{"sessionId":"","id":"alias","cwd":""}"#,
            r#"{"session_id":false,"sessionId":"alias"}"#,
            "malformed",
        ] {
            assert_eq!(
                transcript_route_metadata(row, "stem"),
                ("stem".into(), None)
            );
        }
        let head = r#"{"session_id":"first","sessionId":"alias","cwd":""}
{"sessionId":"second","id":"alias","cwd":" ./keep//cwd "}
malformed
{"id":" last ","cwd":"/later"}"#;
        let (id, cwd) = transcript_route_metadata(head, "stem");
        assert_eq!(id, " last ");
        assert_eq!(cwd.unwrap().as_os_str(), " ./keep//cwd ");
        assert_eq!(
            transcript_route_metadata(r#"{"sessionId":"second","id":"alias"}"#, "stem").0,
            "second"
        );
    }

    #[test]
    fn hook_evidence_keeps_raw_fields_and_lexical_path_matching() {
        let payload = serde_json::json!({"hookEventName": null, "sessionId": 42});
        assert_eq!(hook_event_field(&payload), Some(&Value::Null));
        assert_eq!(hook_session_field(&payload), Some(&serde_json::json!(42)));
        let aliases = serde_json::json!({"hook_event_name": "Stop", "session_id": "alias"});
        assert_eq!(hook_event_field(&aliases), None);
        assert_eq!(hook_session_field(&aliases), None);
        assert!(hook_transcript_path_matches("history.grok-copy.jsonl"));
        assert!(!hook_transcript_path_matches("history.Grok-copy.jsonl"));
    }

    #[test]
    fn active_session_path_is_lexical_and_array_is_required() {
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(
            active_sessions_path(Path::new("relative/./home")).as_os_str(),
            format!("relative/./home{sep}.grok{sep}active_sessions.json").as_str()
        );
        assert!(parse_active_sessions("[]").unwrap().is_empty());
        for input in ["null", "{}", "[", "[] []"] {
            assert!(parse_active_sessions(input).is_err(), "{input}");
        }
    }

    #[test]
    fn active_session_rows_keep_invalid_values_and_native_field_precedence() {
        let rows = parse_active_sessions(
            r#"[
                {"pid": 4294967299, "session_id": null, "sessionId": "shadowed", "cwd": 4},
                {"pid": -1, "session_id": "  ", "sessionId": "shadowed", "cwd": "  "},
                {"pid": "3", "sessionId": " alias ", "cwd": " relative//a/../b "},
                {"pid": 4, "session_id": " primary ", "sessionId": "shadowed"},
                null
            ]"#,
        )
        .unwrap();
        let decoded: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    row.pid(),
                    row.session_id(),
                    row.cwd().and_then(Path::to_str),
                )
            })
            .collect();
        assert_eq!(
            decoded,
            [
                (3, None, None),
                (0, None, None),
                (0, Some("alias"), Some("relative//a/../b")),
                (4, Some("primary"), None),
                (0, None, None),
            ]
        );
    }

    #[test]
    fn headless_summary_aliases_are_independent() {
        for raw in [
            r#"{"session_kind":"headless"}"#,
            r#"{"session_kind":"subagent","info":{"session_kind":" HEADLESS "}}"#,
            r#"{"session_kind":null,"info":{"session_kind":4},"sessionKind":"Headless"}"#,
        ] {
            assert!(is_headless_record(raw), "{raw}");
        }
        for raw in [
            r#"{"session_kind":"subagent"}"#,
            r#"{"sessionKind":"headless"}{"#,
        ] {
            assert!(!is_headless_record(raw), "{raw}");
        }
    }

    #[test]
    fn summary_keys_shadow_aliases_and_title_order_is_preserved() {
        let summary = serde_json::json!({
            "info": {"id": null, "cwd": "   "},
            "id": "shadowed", "cwd": "/shadowed",
            "updated_at": 4, "last_active_at": "shadowed",
            "session_summary": "  First ReGiStErEd here",
            "generated_title": "second registers here",
            "last_turn_summary": "  Third_3 ONLINE "
        });
        let metadata = summary_metadata(&summary);
        assert_eq!(metadata.session_id, None);
        assert_eq!(metadata.cwd, None);
        assert_eq!(metadata.updated_at, None);
        assert_eq!(
            summary_persona_candidates(&summary).collect::<Vec<_>>(),
            ["First", "Third_3"]
        );
    }

    #[test]
    fn usage_flat_and_directory_transcripts_have_distinct_id_rules() {
        let direct_history = Path::new("sessions/chat_history.jsonl");
        assert_eq!(
            usage_flat_transcript_stem(direct_history),
            Some("chat_history")
        );
        assert_eq!(
            usage_directory_transcript_session_id(direct_history),
            Some("sessions")
        );
        assert_eq!(
            usage_flat_transcript_stem(Path::new("sessions/id.json")),
            None
        );
        assert_eq!(
            usage_directory_transcript_session_id(Path::new(
                "sessions/a/b/ raw id /chat_history.jsonl"
            )),
            Some(" raw id ")
        );
        for path in ["sessions/id/summary.json", "sessions/id/other.jsonl"] {
            assert_eq!(usage_directory_transcript_session_id(Path::new(path)), None);
        }
    }
}
