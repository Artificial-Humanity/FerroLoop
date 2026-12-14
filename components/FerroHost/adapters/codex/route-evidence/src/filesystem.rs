//! Files used to discover native Codex routes.

use std::fs;
use std::path::{Path, PathBuf};

use super::{
    SessionIndexRouteRecord, route_transcript_root, session_index_path, session_index_route_record,
};

/// Rollout candidates in depth-first directory iteration order, through depth four.
/// A directory symlink follows its target. Other entries qualify by their exact
/// `jsonl` extension without a separate regular-file check.
pub fn rollout_files(home: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_rollout_files(&route_transcript_root(home), 0, &mut files);
    files
}

fn collect_rollout_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 || !dir.is_dir() {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_rollout_files(&p, depth + 1, out);
        } else if p.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            out.push(p);
        }
    }
}

/// A readable session index and its lexical source path.
pub struct SessionIndex {
    path: PathBuf,
    text: String,
}

impl SessionIndex {
    /// The index file path, for the caller's freshness checks.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Decode route records in original line order, skipping malformed rows.
    pub fn records(&self) -> impl Iterator<Item = SessionIndexRouteRecord> + '_ {
        self.text.lines().filter_map(session_index_route_record)
    }
}

/// Read the full session index as UTF-8. Missing, unreadable and invalid files
/// supply no records.
pub fn read_session_index(home: &Path) -> Option<SessionIndex> {
    let path = session_index_path(home);
    let text = fs::read_to_string(&path).ok()?;
    Some(SessionIndex { path, text })
}
