/// Classify only the known Claude project layout; unrelated files must never
/// be discarded as duplicate usage or legacy workflow journals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeWorkflowPath {
    Subagent { canonical: String, workflow: bool },
    Journal,
}

/// Match the raw hyphenated UUID spelling used by Claude transcripts.
pub fn is_valid_transcript_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

pub fn claude_workflow_path(path: &str) -> Option<ClaudeWorkflowPath> {
    let parts: Vec<_> = path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    let i = parts
        .windows(2)
        .position(|w| w == [".claude", "projects"])?;
    let tail = &parts[i + 2..];
    if tail.len() < 4 || tail[2] != "subagents" {
        return None;
    }
    let uuid = tail[1];
    if !is_valid_transcript_uuid(uuid) {
        return None;
    }
    let (file, workflow) = match &tail[3..] {
        [file] => (*file, false),
        ["workflows", wf, file] if wf.starts_with("wf_") => (*file, true),
        _ => return None,
    };
    if workflow && file == "journal.jsonl" {
        return Some(ClaudeWorkflowPath::Journal);
    }
    if !file.starts_with("agent-") || !file.ends_with(".jsonl") {
        return None;
    }
    let canonical = format!("{}/{}/{}/{}", parts[..i].join("/"), tail[0], uuid, file);
    Some(ClaudeWorkflowPath::Subagent {
        canonical,
        workflow,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_paths_use_the_same_raw_uuid_spelling_as_transcript_targets() {
        const RAW_UUID: &str = "ABCDEF12-3456-789A-bcde-F01234567890";
        let path =
            format!("/home/user/.claude/projects/project/{RAW_UUID}/subagents/agent-x.jsonl");
        assert!(is_valid_transcript_uuid(RAW_UUID));
        assert!(matches!(
            claude_workflow_path(&path),
            Some(ClaudeWorkflowPath::Subagent { canonical, workflow: false })
                if canonical.contains(RAW_UUID)
        ));
        for id in [
            " abcdef12-3456-789a-bcde-f01234567890",
            "abcdef12-3456-789a-bcde-f01234567890 ",
            "abcdef1-23456-789a-bcde-f01234567890",
            "abcdef12-3456-789a-bcde-f0123456789g",
            "ébcdef1-3456-789a-bcde-f01234567890",
        ] {
            let path = format!("/home/user/.claude/projects/project/{id}/subagents/agent-x.jsonl");
            assert!(!is_valid_transcript_uuid(id), "{id:?}");
            assert_eq!(claude_workflow_path(&path), None);
        }
    }
}
