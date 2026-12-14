//! Native Antigravity brain entries used for passive route discovery.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{brain_root_from_cli, cli_root};

/// A brain entry's raw conversation ID and lexical compact transcript path.
pub struct PassiveBrainCandidate {
    pub conversation_id: String,
    pub transcript_path: PathBuf,
}

/// Open the passive brain directory and yield candidate paths in directory order.
/// Errors opening the root are returned immediately. Individual entry errors
/// appear in the iterator. Non-UTF-8 names are skipped and transcript paths are
/// constructed without checking the entry type or probing the transcript.
pub fn passive_brain_candidates(
    home: &Path,
) -> io::Result<impl Iterator<Item = io::Result<PassiveBrainCandidate>>> {
    Ok(
        fs::read_dir(brain_root_from_cli(&cli_root(home)))?.filter_map(|entry| match entry {
            Ok(entry) => candidate_for_path(&entry.path()).map(Ok),
            Err(error) => Some(Err(error)),
        }),
    )
}

fn candidate_for_path(conversation_path: &Path) -> Option<PassiveBrainCandidate> {
    Some(PassiveBrainCandidate {
        conversation_id: conversation_path.file_name()?.to_str()?.to_owned(),
        transcript_path: conversation_path.join(".system_generated/logs/transcript.jsonl"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passive_paths_keep_native_brain_joins_and_the_literal_transcript_suffix() {
        let sep = std::path::MAIN_SEPARATOR;
        let home = Path::new("raw/../home");
        let cli_dir = cli_root(home);
        let expected_cli = format!("raw/../home{sep}.gemini{sep}antigravity-cli");
        assert_eq!(cli_dir.as_os_str(), expected_cli.as_str());
        let brain = brain_root_from_cli(&cli_dir);
        let expected_brain = format!("{expected_cli}{sep}brain");
        assert_eq!(brain.as_os_str(), expected_brain.as_str());

        let candidate = candidate_for_path(&brain.join(" raw.id ")).unwrap();
        assert_eq!(candidate.conversation_id, " raw.id ");
        assert_eq!(
            candidate.transcript_path.as_os_str(),
            format!("{expected_brain}{sep} raw.id {sep}.system_generated/logs/transcript.jsonl")
                .as_str(),
        );
    }
}
