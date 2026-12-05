use fl_watch::usage::{ClaudeWorkflowPath, claude_workflow_path};

const UUID: &str = "01234567-89AB-cdef-0123-456789abcdef";

#[test]
fn classifies_legacy_and_workflow_subagents_with_lexical_canonical_paths() {
    let cases = [
        (
            format!(".claude/projects/project/{UUID}/subagents/agent-X.jsonl"),
            format!("/project/{UUID}/agent-X.jsonl"),
            false,
        ),
        (
            format!(
                "/home//me/.claude/projects/project/{UUID}/subagents/workflows/wf_/agent-X.jsonl"
            ),
            format!("home/me/project/{UUID}/agent-X.jsonl"),
            true,
        ),
        (
            format!(
                r"C:\Users/Me\.claude\projects\project/{UUID}\subagents\workflows\wf_7\agent-X.jsonl"
            ),
            format!("C:/Users/Me/project/{UUID}/agent-X.jsonl"),
            true,
        ),
    ];
    for (input, canonical, workflow) in cases {
        assert_eq!(
            claude_workflow_path(&input),
            Some(ClaudeWorkflowPath::Subagent {
                canonical,
                workflow
            }),
            "{input}"
        );
    }
}

#[test]
fn requires_the_first_exact_native_layout_and_rejects_other_files() {
    let root = format!(".claude/projects/project/{UUID}/subagents");
    assert_eq!(
        claude_workflow_path(&format!("{root}/workflows/wf_7/journal.jsonl")),
        Some(ClaudeWorkflowPath::Journal)
    );

    let rejected = [
        format!(".claude/projects/shadow/{root}/agent-X.jsonl"),
        format!(".Claude/projects/project/{UUID}/subagents/agent-X.jsonl"),
        format!(".claude/projects/project/{UUID}/Subagents/agent-X.jsonl"),
        format!("{root}/journal.jsonl"),
        format!("{root}/workflows/WF_7/journal.jsonl"),
        format!("{root}/workflows/wf7/agent-X.jsonl"),
        format!("{root}/workflows/wf_7/deeper/agent-X.jsonl"),
        format!("{root}/Agent-X.jsonl"),
        format!("{root}/agent-X.JSONL"),
        format!(
            ".claude/projects/project/{}/subagents/agent-X.jsonl",
            UUID.replace('-', "_")
        ),
        format!(
            ".claude/projects/project/{}/subagents/agent-X.jsonl",
            UUID.replace("01", "é")
        ),
    ];
    for input in rejected {
        assert_eq!(claude_workflow_path(&input), None, "{input}");
    }
}
