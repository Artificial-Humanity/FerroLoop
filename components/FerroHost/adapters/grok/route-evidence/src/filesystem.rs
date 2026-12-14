use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{
    ActiveSessionRecord, active_sessions_path, default_sessions_root, flat_transcript_path,
    is_headless_record, parse_active_sessions, session_history_path,
};

/// Read active-session rows in file order. A missing or invalid file provides no evidence.
pub fn read_active_sessions(home: &Path) -> Option<Vec<ActiveSessionRecord>> {
    let raw = fs::read_to_string(active_sessions_path(home)).ok()?;
    parse_active_sessions(&raw).ok()
}

/// Return the native summary path inside the caller-selected session directory.
pub fn session_summary_path(session_dir: &Path) -> PathBuf {
    session_dir.join("summary.json")
}

/// The physical entries considered by native Grok route discovery.
pub enum RouteCandidate {
    /// A root-level JSON or JSONL transcript with a UTF-8 stem.
    FlatTranscript { path: PathBuf, stem: String },
    /// A session directory with a history or summary file when discovered.
    SessionDirectory(PathBuf),
}

fn entry_paths(dir: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
}

/// Find the native Grok history for a caller-validated session ID. Prefer a direct session
/// directory, then a flat transcript, then the first nested history in directory order.
pub fn find_session_transcript(home: &Path, session_id: &str) -> Option<PathBuf> {
    let sessions_root = default_sessions_root(home);
    if !sessions_root.is_dir() {
        return None;
    }

    let direct_chat = session_history_path(&sessions_root.join(session_id));
    if direct_chat.is_file() {
        return Some(direct_chat);
    }
    let direct_jsonl = flat_transcript_path(&sessions_root, session_id);
    if direct_jsonl.is_file() {
        return Some(direct_jsonl);
    }

    entry_paths(&sessions_root)
        .map(|entry| session_history_path(&entry.join(session_id)))
        .find(|candidate| candidate.is_file())
}

fn has_route_files(dir: &Path) -> bool {
    session_history_path(dir).is_file() || session_summary_path(dir).is_file()
}

/// Enumerate root-level files and session directories in native directory order.
/// Only look one level deeper when a root directory lacks both route files.
pub fn route_candidates(sessions_root: &Path) -> impl Iterator<Item = RouteCandidate> + use<> {
    entry_paths(sessions_root).flat_map(|path| {
        let (candidate, project) = if path.is_dir() {
            if has_route_files(&path) {
                (Some(RouteCandidate::SessionDirectory(path)), None)
            } else {
                (None, Some(path))
            }
        } else if matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("json" | "jsonl")
        ) && let Some(stem) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_owned)
        {
            (Some(RouteCandidate::FlatTranscript { path, stem }), None)
        } else {
            (None, None)
        };

        candidate.into_iter().chain(
            project
                .into_iter()
                .flat_map(|project| entry_paths(&project))
                .filter(|child| child.is_dir() && has_route_files(child))
                .map(RouteCandidate::SessionDirectory),
        )
    })
}

/// Get the directory's fallback session ID used in route discovery.
pub fn route_directory_id(dir: &Path) -> Option<&str> {
    dir.file_name()?
        .to_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

/// Enumerate exact session directories for process lookup in native directory order.
/// The supplied ID is used as given, including when a matching directory lacks route files.
pub fn session_directories<'a>(
    sessions_root: &Path,
    session_id: &'a str,
) -> impl Iterator<Item = PathBuf> + use<'a> {
    entry_paths(sessions_root).filter_map(move |path| {
        if !path.is_dir() {
            return None;
        }
        if path.file_name().and_then(|name| name.to_str()) == Some(session_id) {
            return Some(path);
        }
        let nested = path.join(session_id);
        nested.is_dir().then_some(nested)
    })
}

/// Read the summary document for the caller's metadata and persona inspection.
pub fn read_session_summary(summary_path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(summary_path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Check a native summary for headless mode. Missing or unreadable summaries may be pending.
pub fn summary_is_headless(summary_path: &Path) -> bool {
    fs::read_to_string(summary_path).is_ok_and(|raw| is_headless_record(&raw))
}

/// Most bytes read from a flat session file per headless metadata check.
const FLAT_FILE_READ_CAP: u64 = 1 << 20;

/// Check the first line of a flat session for headless mode. For `.json`, also check the
/// whole bounded document so pretty-printed metadata is recognized.
pub fn flat_file_is_headless(path: &Path) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut head = String::new();
    if BufReader::new(file.take(FLAT_FILE_READ_CAP))
        .read_line(&mut head)
        .is_err()
    {
        return false;
    }
    if is_headless_record(head.trim()) {
        return true;
    }
    // A document larger than the cap is cut mid-object and fails to parse.
    path.extension().and_then(|e| e.to_str()) == Some("json")
        && fs::File::open(path).is_ok_and(|file| {
            let mut raw = String::new();
            file.take(FLAT_FILE_READ_CAP)
                .read_to_string(&mut raw)
                .is_ok_and(|_| is_headless_record(&raw))
        })
}

/// Check for a headless summary beside the transcript, then at the root and one project deep.
pub fn session_is_headless(
    sessions_root: &Path,
    session_id: &str,
    transcript_path: Option<&Path>,
) -> bool {
    if let Some(dir) = transcript_path.and_then(Path::parent)
        && summary_is_headless(&session_summary_path(dir))
    {
        return true;
    }
    let sid = session_id.trim();
    // Reject IDs that could climb out of the sessions tree.
    if sid.is_empty() || sid.contains(['/', '\\']) || sid == "." || sid == ".." {
        return false;
    }
    if summary_is_headless(&session_summary_path(&sessions_root.join(sid))) {
        return true;
    }
    entry_paths(sessions_root)
        .any(|path| path.is_dir() && summary_is_headless(&session_summary_path(&path.join(sid))))
}
