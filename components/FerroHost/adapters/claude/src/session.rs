use std::fs;
use std::path::{Path, PathBuf};

use ferrohost_claude_session_maintenance::{
    estimate_claude_post_compaction_context, find_claude_active_session_transcript_path,
    find_claude_session_transcript_path, repair_claude_session_transcript_tail,
};

use ferrohost_claude_terminal::{CLAUDE_BINARY, validate_session_id};
use ferrohost_contracts::{
    Adapter, PostCompactionContext, Session, TeardownOutcome, TeardownTarget, VendorAdapterError,
};

/// Locate, inspect, repair, and archive Claude Code transcripts.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClaudeSessionAdapter;

impl Adapter for ClaudeSessionAdapter {
    fn vendor_id(&self) -> &'static str {
        CLAUDE_BINARY
    }
}

impl ClaudeSessionAdapter {
    /// Locate the exact transcript under `home_dir/.claude/projects`, then under
    /// `home_dir/.claude/archived`, in sorted project directory order.
    pub fn find_session_transcript_path(
        &self,
        home_dir: &Path,
        vendor_session_id: &str,
    ) -> Result<Option<PathBuf>, VendorAdapterError> {
        find_claude_session_transcript_path(home_dir, vendor_session_id, true)
    }
}

impl Session for ClaudeSessionAdapter {
    fn find_active_session_transcript_path(
        &self,
        home_dir: &Path,
        vendor_session_id: &str,
    ) -> Result<Option<PathBuf>, VendorAdapterError> {
        find_claude_active_session_transcript_path(home_dir, vendor_session_id)
    }

    fn repair_session_transcript_tail(
        &self,
        transcript_path: &Path,
    ) -> Result<usize, VendorAdapterError> {
        repair_claude_session_transcript_tail(transcript_path)
    }

    fn estimate_post_compaction_context(
        &self,
        transcript_path: &Path,
    ) -> Result<PostCompactionContext, VendorAdapterError> {
        estimate_claude_post_compaction_context(transcript_path)
    }

    fn archive(&self, target: &TeardownTarget) -> Result<TeardownOutcome, VendorAdapterError> {
        let raw_sid = target.vendor_session_id.as_deref().unwrap_or("");
        let session_id = validate_session_id(raw_sid, "archive")?;

        let Some(home) = target
            .home_dir
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
        else {
            return Ok(TeardownOutcome::AlreadyAbsent);
        };

        let projects_dir = home.join(".claude").join("projects");
        let archived_root = home.join(".claude").join("archived");
        let target_file = format!("{session_id}.jsonl");
        let mut archived_any = false;

        if let Ok(entries) = fs::read_dir(&projects_dir) {
            for entry in entries.flatten() {
                let proj_path = entry.path();
                if !proj_path.is_dir() {
                    continue;
                }
                let src = proj_path.join(&target_file);
                if !src.is_file() {
                    continue;
                }
                let slug = entry.file_name();
                let dst_dir = archived_root.join(slug);
                fs::create_dir_all(&dst_dir).map_err(|e| VendorAdapterError::Transport {
                    vendor: CLAUDE_BINARY.into(),
                    reason: format!(
                        "failed to create archive directory {}: {e}",
                        dst_dir.display()
                    ),
                })?;
                let dst = dst_dir.join(&target_file);
                fs::rename(&src, &dst).map_err(|e| VendorAdapterError::Transport {
                    vendor: CLAUDE_BINARY.into(),
                    reason: format!(
                        "failed to archive Claude transcript {} to {}: {e}",
                        src.display(),
                        dst.display()
                    ),
                })?;
                archived_any = true;
            }
        }

        if archived_any {
            Ok(TeardownOutcome::Completed)
        } else {
            Ok(TeardownOutcome::AlreadyAbsent)
        }
    }
}

#[cfg(test)]
mod tests {
    use ferrohost_claude_session_maintenance::{
        MAX_CLAUDE_TAIL_REPAIR_SCAN_BYTES, MAX_CLAUDE_TRANSCRIPT_READ_BYTES,
    };
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn bounded_tail_repair_refuses_to_cut_back_to_a_record_outside_the_window() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join(".claude/projects/test");
        fs::create_dir_all(&project).unwrap();
        let path = project.join("session.jsonl");
        let prefix = b"{\"type\":\"user\",\"content\":\"valid\"}\n";
        let mut raw = prefix.to_vec();
        raw.resize(
            prefix.len() + MAX_CLAUDE_TAIL_REPAIR_SCAN_BYTES as usize,
            b'x',
        );
        fs::write(&path, &raw).unwrap();

        assert_eq!(
            ClaudeSessionAdapter.repair_session_transcript_tail(&path),
            Err(VendorAdapterError::Transport {
                vendor: "claude".into(),
                reason: "transcript has no valid JSONL lines before torn tail within scan window"
                    .into(),
            })
        );
        assert_eq!(fs::read(&path).unwrap(), raw);
        assert_eq!(fs::read_dir(&project).unwrap().count(), 1);
    }

    #[test]
    fn post_compaction_estimate_rejects_an_oversized_file_without_mutating_it() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join(".claude/projects/test");
        fs::create_dir_all(&project).unwrap();
        let path = project.join("session.jsonl");
        let size = MAX_CLAUDE_TRANSCRIPT_READ_BYTES + 1;
        let file = fs::File::create(&path).unwrap();
        file.set_len(size).unwrap();

        assert_eq!(
            ClaudeSessionAdapter.estimate_post_compaction_context(&path),
            Err(VendorAdapterError::Transport {
                vendor: "claude".into(),
                reason: format!(
                    "Claude transcript {} exceeds maximum size ({size} > {MAX_CLAUDE_TRANSCRIPT_READ_BYTES} bytes)",
                    path.display()
                ),
            })
        );
        assert_eq!(fs::metadata(&path).unwrap().len(), size);
        assert_eq!(fs::read_dir(&project).unwrap().count(), 1);
    }
}
