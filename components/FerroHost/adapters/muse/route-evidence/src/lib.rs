//! Lexical Muse route evidence and native prompt planning.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

mod filesystem;
mod terminal_prompt;

pub use filesystem::{
    SessionTranscript, filesystem_lookup_id, find_transcript_by_session_id,
    resolve_session_directory, route_session_roots, transcript_lookup_id, transcripts,
};
pub use terminal_prompt::{
    MuseTerminalPromptRoute, ordered_terminal_targets, terminal_prompt_envelope,
};

/// Canonical vendor name for Muse routes.
pub const VENDOR_ID: &str = "muse";

/// Raw persona hints from a transcript target, with qualification kept separate.
#[derive(Debug, PartialEq, Eq)]
pub enum TranscriptTargetPersonaHint<'a> {
    Qualified(&'a str),
    Bare(&'a str),
}

/// Match a Muse vendor field at the first dot or colon, preferring the prefix.
pub fn transcript_target_persona_hint(target: &str) -> Option<TranscriptTargetPersonaHint<'_>> {
    match target.split_once(['.', ':']) {
        None => Some(TranscriptTargetPersonaHint::Bare(target)),
        Some((first, second)) if first.eq_ignore_ascii_case(VENDOR_ID) => {
            Some(TranscriptTargetPersonaHint::Qualified(second))
        }
        Some((first, second)) if second.eq_ignore_ascii_case(VENDOR_ID) => {
            Some(TranscriptTargetPersonaHint::Qualified(first))
        }
        Some(_) => None,
    }
}

/// Name of the tmux session shared by Muse windows.
pub const SHARED_TMUX_SESSION: &str = "muse";

/// Build the tmux command prefix for opening a window in the shared Muse session.
pub fn shared_tmux_spawn_prefix(
    session_runs: bool,
    window: &str,
    output_format: &str,
) -> Vec<String> {
    let (command, session_flag, session_target) = if session_runs {
        ("new-window", "-t", format!("={SHARED_TMUX_SESSION}:"))
    } else {
        ("new-session", "-s", SHARED_TMUX_SESSION.to_owned())
    };
    vec![
        command.to_owned(),
        "-d".to_owned(),
        "-P".to_owned(),
        "-F".to_owned(),
        output_format.to_owned(),
        session_flag.to_owned(),
        session_target,
        "-n".to_owned(),
        window.to_owned(),
    ]
}

/// Address a window in the shared session, preserving the supplied window name.
pub fn shared_tmux_window_target(window: &str) -> String {
    format!("{SHARED_TMUX_SESSION}:{window}")
}

/// Match an exact shared-session address with a nonempty window name.
pub fn is_shared_tmux_window_target(target: &str) -> bool {
    target
        .strip_prefix(SHARED_TMUX_SESSION)
        .and_then(|suffix| suffix.strip_prefix(':'))
        .is_some_and(|window| !window.is_empty())
}

/// A Muse tmux name and the raw field that may name its persona.
#[derive(Debug, PartialEq, Eq)]
pub enum TmuxPersonaCandidate<'a> {
    Shared(&'a str),
    PerPersona(&'a str),
}

/// Read the exact tmux name forms, checking the shared session first.
pub fn tmux_persona_candidate<'a>(
    session: &'a str,
    window: &'a str,
) -> Option<TmuxPersonaCandidate<'a>> {
    if session == SHARED_TMUX_SESSION {
        Some(TmuxPersonaCandidate::Shared(window))
    } else if window == VENDOR_ID {
        Some(TmuxPersonaCandidate::PerPersona(session))
    } else {
        None
    }
}

/// Read the native hook event field, preserving presence for non-string values.
pub fn hook_event_field(payload: &Value) -> Option<&Value> {
    payload.get("event")
}

/// Match the Muse hook's case-sensitive markers in a lossy transcript path string.
pub fn hook_transcript_path_matches(path: &str) -> bool {
    path.contains(".muse") || path.contains("/muse/")
}

/// Prefix accepted before a native ID in legacy session lookups.
pub const LEGACY_SESSION_ID_PREFIX: &str = "muse-";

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
    "muse_exe",
    "transcript_path",
    "tmux_session",
    "tmux_window",
    "socket_path",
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

/// Session ID exported by the Muse harness.
pub const SESSION_ID_ENV: &str = "MUSE_SESSION_ID";

const SESSION_TRANSCRIPT: &str = "session.jsonl";

/// Return the default Muse data directory with native path separators.
pub fn default_data_dir(home: &Path) -> PathBuf {
    home.join(".local").join("share").join(VENDOR_ID)
}

/// Match the case-sensitive Muse name anywhere in a lossy transcript path string.
pub fn has_transcript_path_marker(path: &str) -> bool {
    path.contains(VENDOR_ID)
}

/// Return the default Muse session root under the given home.
pub fn default_sessions_root(home: &Path) -> PathBuf {
    home.join(".local/share/muse/sessions")
}

/// Return the default directory-backed Muse transcript with native path separators.
pub fn default_transcript_path(home: &Path, session_id: &str) -> PathBuf {
    filesystem::route_sessions_root(home)
        .join(session_id)
        .join(SESSION_TRANSCRIPT)
}

/// Match the basename used by directory-backed Muse session transcripts.
pub fn is_session_transcript(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()) == Some(SESSION_TRANSCRIPT)
}

/// The Usage ID comes from the immediate parent, including hidden or subagent directories.
pub fn usage_transcript_session_id(path: &Path) -> Option<&str> {
    if !is_session_transcript(path) {
        return None;
    }
    path.parent()?.file_name()?.to_str()
}

/// Match the versioned CLI prefix, with or without a suffix.
pub fn is_versioned_cli_basename(basename: &str) -> bool {
    basename.starts_with("muse-bin-")
}

/// Parse Muse flat-transcript and exact-lookup identity from a caller-bounded head.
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
    fn transcript_target_persona_hints_keep_the_first_separator_and_raw_spelling() {
        use TranscriptTargetPersonaHint::{Bare, Qualified};

        for (target, expected) in [
            ("MUSE.Muse", Some(Qualified("Muse"))),
            ("mUsE: Fay.More", Some(Qualified(" Fay.More"))),
            ("Fay :MUSE", Some(Qualified("Fay "))),
            ("muse.", Some(Qualified(""))),
            (":MUSE", Some(Qualified(""))),
            ("muse", Some(Bare("muse"))),
            (" =Fay ", Some(Bare(" =Fay "))),
            ("", Some(Bare(""))),
            ("Fay:Other.muse", None),
            ("Muse :Fay", None),
            ("Muſe:Fay", None),
        ] {
            assert_eq!(
                transcript_target_persona_hint(target),
                expected,
                "{target:?}"
            );
        }
    }

    #[test]
    fn shared_tmux_window_addresses_are_lexical() {
        for (window, target, recognized) in [
            ("ada", "muse:ada", true),
            ("muse", "muse:muse", true),
            ("", "muse:", false),
            (" ", "muse: ", true),
            ("  Ada:child  ", "muse:  Ada:child  ", true),
        ] {
            assert_eq!(shared_tmux_window_target(window), target);
            assert_eq!(
                is_shared_tmux_window_target(target),
                recognized,
                "{target:?}"
            );
        }
        for target in [
            "muse",
            "Muse:ada",
            "muse-copy:ada",
            "muse :ada",
            "Ada:muse",
            "=muse:=ada",
        ] {
            assert!(!is_shared_tmux_window_target(target), "{target:?}");
        }
    }

    #[test]
    fn tmux_persona_candidate_uses_exact_names_and_prefers_the_shared_session() {
        use TmuxPersonaCandidate::{PerPersona, Shared};

        for (session, window, expected) in [
            ("muse", "  Ada-Old  ", Some(Shared("  Ada-Old  "))),
            ("  Ada-Old  ", "muse", Some(PerPersona("  Ada-Old  "))),
            ("muse", "muse", Some(Shared("muse"))),
            ("muse", "", Some(Shared(""))),
            ("Muse", "muse", Some(PerPersona("Muse"))),
            ("muse", "MUSE", Some(Shared("MUSE"))),
            ("MUSE", "Ada", None),
            ("Ada", "Muse", None),
            ("muse ", "Ada", None),
            ("Ada", "muse-copy", None),
        ] {
            assert_eq!(tmux_persona_candidate(session, window), expected);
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
    fn hook_evidence_keeps_the_raw_event_and_lexical_path_matching() {
        let payload = serde_json::json!({"event": false});
        assert_eq!(hook_event_field(&payload), Some(&Value::Bool(false)));
        assert_eq!(
            hook_event_field(&serde_json::json!({"hookEventName": "Stop"})),
            None
        );
        assert!(hook_transcript_path_matches("session.muse-copy.jsonl"));
        assert!(hook_transcript_path_matches("share/muse/session.jsonl"));
        assert!(!hook_transcript_path_matches("share/Muse/session.jsonl"));
        assert!(!hook_transcript_path_matches("muse/session.jsonl"));
    }

    #[test]
    fn usage_transcript_session_id_keeps_the_raw_parent() {
        for (path, id) in [
            (
                "sessions/.hidden/subagent id /session.jsonl",
                Some("subagent id "),
            ),
            ("sessions/.hidden/session.jsonl", Some(".hidden")),
            ("sessions/session.jsonl", Some("sessions")),
            ("sessions/flat.jsonl", None),
            ("session.jsonl", None),
        ] {
            assert_eq!(usage_transcript_session_id(Path::new(path)), id);
        }
    }
}
