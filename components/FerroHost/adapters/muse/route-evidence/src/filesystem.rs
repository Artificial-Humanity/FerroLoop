//! Native Muse route discovery on the filesystem.

use std::fs;
use std::path::{Path, PathBuf};

use super::{SESSION_TRANSCRIPT, VENDOR_ID, default_data_dir};

/// A Muse transcript file found under a `sessions` directory.
pub struct SessionTranscript {
    /// Lexical path from the directory walk.
    pub path: PathBuf,
    /// File stem (the session id of the flat `<id>.jsonl` form).
    pub stem: String,
    /// The session directory's name, for the nested `.../<id>/session.jsonl` form.
    pub dir_session_id: Option<String>,
}

/// The most transcript files one Muse scan reads, and the deepest a file may lie below `sessions`
/// (`YYYY/MM/DD/<id>/session.jsonl` is 5).
const MUSE_MAX_TRANSCRIPTS: usize = 2000;
const MUSE_MAX_DEPTH: usize = 5;

pub(super) fn route_sessions_root(home: &Path) -> PathBuf {
    default_data_dir(home).join("sessions")
}

/// Return native route roots in default-first order. The caller selects whether to expose XDG.
pub fn route_session_roots(home: &Path, xdg_data_home: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = vec![route_sessions_root(home)];
    if let Some(xdg) = xdg_data_home {
        let root = xdg.join(VENDOR_ID).join("sessions");
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

/// Normalize a direct transcript lookup ID. An empty value permits persona lookup.
pub fn transcript_lookup_id(session_id: &str) -> Option<&str> {
    let session_id = session_id.trim();
    (!session_id.is_empty()).then_some(session_id)
}

/// Normalize an ID for filesystem resolution, which can also select a session directory.
pub fn filesystem_lookup_id(session_id: &str) -> Option<&str> {
    let session_id = transcript_lookup_id(session_id)?;
    (!session_id.contains(['/', '\\']) && !session_id.starts_with('.')).then_some(session_id)
}

/// Find the first transcript with the exact ID in the supplied scan order.
/// Read a transcript's shared row metadata only when its directory ID and stem do not match.
pub fn find_transcript_by_session_id<'a>(
    transcripts: &'a [SessionTranscript],
    session_id: &str,
    mut read_row_session_id: impl FnMut(&Path, &str) -> String,
) -> Option<&'a Path> {
    transcripts
        .iter()
        .find(|transcript| {
            transcript.dir_session_id.as_deref() == Some(session_id)
                || transcript.stem == session_id
                || read_row_session_id(&transcript.path, &transcript.stem) == session_id
        })
        .map(|transcript| transcript.path.as_path())
}

/// Find the first exact session directory, returning its transcript path when it is a file.
pub fn resolve_session_directory(roots: &[PathBuf], session_id: &str) -> Option<PathBuf> {
    for root in roots {
        let mut stack = vec![(root.clone(), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            let Ok(read_dir) = fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<_> = read_dir.flatten().collect();
            entries.sort_by_key(|e| std::cmp::Reverse(e.file_name()));
            let mut subdirs = Vec::new();
            for entry in entries {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if !kind.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || name.to_ascii_lowercase().contains("subagent") {
                    continue;
                }
                let path = entry.path();
                if name == session_id {
                    let candidate = path.join(SESSION_TRANSCRIPT);
                    return Some(if candidate.is_file() { candidate } else { path });
                }
                if depth + 1 < MUSE_MAX_DEPTH {
                    subdirs.push((path, depth + 1));
                }
            }
            stack.extend(subdirs.into_iter().rev());
        }
    }
    None
}

/// Muse transcripts under `sessions_dir`, newest names first: the flat `<id>.jsonl` form and the
/// nested `YYYY/MM/DD/<id>/session.jsonl` form. Symlink entries and dot-directories
/// (`.msp-view-*`) and anything below a `subagent` directory are skipped, and the scan is bounded
/// by `MUSE_MAX_DEPTH` and `MUSE_MAX_TRANSCRIPTS`.
pub fn transcripts(sessions_dir: &Path) -> Vec<SessionTranscript> {
    let mut found = Vec::new();
    let mut stack = vec![(sessions_dir.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = read_dir.flatten().collect();
        entries.sort_by_key(|e| std::cmp::Reverse(e.file_name()));
        let mut subdirs = Vec::new();
        for entry in entries {
            // `file_type` does not follow a symlink: a link is neither a file nor a directory.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            if kind.is_dir() {
                if depth + 1 < MUSE_MAX_DEPTH
                    && !name.starts_with('.')
                    && !name.to_ascii_lowercase().contains("subagent")
                {
                    subdirs.push((path, depth + 1));
                }
            } else if kind.is_file() {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                let transcript = if depth == 0 {
                    (path.extension().and_then(|s| s.to_str()) == Some("jsonl") && !stem.is_empty())
                        .then_some(None)
                } else {
                    (name == SESSION_TRANSCRIPT)
                        .then(|| dir.file_name().and_then(|n| n.to_str()))
                        .flatten()
                        .filter(|id| !id.is_empty())
                        .map(|id| Some(id.to_string()))
                };
                if let Some(dir_session_id) = transcript {
                    found.push(SessionTranscript {
                        path,
                        stem,
                        dir_session_id,
                    });
                    if found.len() >= MUSE_MAX_TRANSCRIPTS {
                        return found;
                    }
                }
            }
        }
        // Largest name last, so the stack pops it first.
        stack.extend(subdirs.into_iter().rev());
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_roots_keep_native_lexical_joins_and_default_priority() {
        let home = Path::new("base/./home");
        let xdg = Path::new("other/../data");
        let separator = std::path::MAIN_SEPARATOR;
        let default_root = format!(
            "base/./home{separator}.local{separator}share{separator}muse{separator}sessions"
        );
        let xdg_root = format!("other/../data{separator}muse{separator}sessions");
        let roots = route_session_roots(home, Some(xdg));
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].as_os_str(), default_root.as_str());
        assert_eq!(roots[1].as_os_str(), xdg_root.as_str());
        assert_eq!(
            route_session_roots(home, Some(&home.join(".local").join("share"))),
            roots[..1]
        );
        assert_eq!(
            route_session_roots(home, Some(Path::new("")))[1].as_os_str(),
            format!("muse{separator}sessions").as_str()
        );
    }

    #[test]
    fn exact_transcript_selection_uses_metadata_in_candidate_order_and_reads_lazily() {
        let candidates = [
            SessionTranscript {
                path: PathBuf::from("z-row.jsonl"),
                stem: "z-row".into(),
                dir_session_id: None,
            },
            SessionTranscript {
                path: PathBuf::from("target.jsonl"),
                stem: "target".into(),
                dir_session_id: None,
            },
            SessionTranscript {
                path: PathBuf::from("target/session.jsonl"),
                stem: "session".into(),
                dir_session_id: Some("target".into()),
            },
        ];
        let found = find_transcript_by_session_id(&candidates, "target", |path, stem| {
            assert_eq!(path, Path::new("z-row.jsonl"));
            assert_eq!(stem, "z-row");
            "target".into()
        });
        assert_eq!(found, Some(Path::new("z-row.jsonl")));

        let found = find_transcript_by_session_id(&candidates, "target", |path, stem| {
            assert_eq!(path, Path::new("z-row.jsonl"));
            stem.into()
        });
        assert_eq!(found, Some(Path::new("target.jsonl")));

        let found = find_transcript_by_session_id(&candidates[2..], "target", |_, _| {
            panic!("an exact directory ID needs no metadata")
        });
        assert_eq!(found, Some(Path::new("target/session.jsonl")));
    }
}
