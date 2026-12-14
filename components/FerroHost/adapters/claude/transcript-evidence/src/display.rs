//! Display markers emitted by the Claude transcript writer.

use serde_json::Value;

/// Whether the record type describes harness traffic in the transcript display.
pub fn is_harness_record(row: &Value) -> bool {
    row.get("type").and_then(Value::as_str).is_some_and(|kind| {
        kind.starts_with("api-request")
            || matches!(
                kind,
                "attachment"
                    | "queue-operation"
                    | "last-prompt"
                    | "file-history-snapshot"
                    | "mode"
                    | "permission-mode"
                    | "atis-latch"
                    | "bridge-session"
                    | "ai-title"
                    | "tools-used"
            )
    })
}

/// Whether Claude flagged this row as a post-compaction summary.
pub fn is_compact_summary(row: &Value) -> bool {
    row.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
}

/// Whether Claude supplied the synthetic-turn marker, regardless of value.
pub fn has_synthetic_reason(row: &Value) -> bool {
    row.get("synthetic_reason").is_some()
}

/// Whether the raw content is a nonempty list of tool results.
/// A present top-level content field takes precedence over nested message content.
pub fn has_only_tool_results(row: &Value) -> bool {
    let raw_content = row
        .get("content")
        .or_else(|| row.pointer("/message/content"));
    raw_content.and_then(Value::as_array).is_some_and(|items| {
        !items.is_empty()
            && items
                .iter()
                .all(|item| item.get("type").and_then(Value::as_str) == Some("tool_result"))
    })
}

/// Openers of Claude Code transcript user turns that the harness, not the operator, wrote.
/// A turn whose text starts with one is a system notice.
const SYSTEM_NOTICE_OPENERS: [&str; 5] = [
    "<task-notification>",
    "<local-command-caveat>",
    "<local-command-stdout>",
    "[SYSTEM NOTIFICATION - NOT USER INPUT]",
    // The summary Claude Code writes after a `/compact` boundary.
    "This session is being continued from a previous conversation",
];

/// Whether the text begins with a Claude harness notice after leading whitespace.
pub fn starts_with_system_notice_opener(text: &str) -> bool {
    let text = text.trim_start();
    SYSTEM_NOTICE_OPENERS
        .iter()
        .any(|opener| text.starts_with(opener))
}

/// Unwrap a single outer `<pasted_content id="X">...</pasted_content id="X">` wrapper when the
/// entire string (ignoring outer whitespace) is enclosed by matching open and close tags with the
/// same non-empty `id` and no sibling block with the same `id` appears inside.
pub fn strip_outer_pasted_content_wrapper(content: &str) -> Option<String> {
    const OPEN_PREFIX: &str = "<pasted_content id=\"";
    let trimmed = content.trim();
    let after_prefix = trimmed.strip_prefix(OPEN_PREFIX)?;
    let id_end = after_prefix.find('"')?;
    let id = &after_prefix[..id_end];
    if id.is_empty()
        || id.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
    {
        return None;
    }
    let after_open = after_prefix[id_end..].strip_prefix("\">")?;
    let close_tag = format!("</pasted_content id=\"{id}\">");
    let raw_inner = after_open.strip_suffix(&close_tag)?;
    let open_tag = format!("<pasted_content id=\"{id}\">");
    // Reject sibling blocks with the same id (`<pasted_content id="X">...</pasted_content id="X"> ... <pasted_content id="X">...</pasted_content id="X">`).
    // Genuine nested paste tags inside a wrapper are backslash-escaped by Claude Code.
    if raw_inner.contains(&close_tag) || raw_inner.contains(&open_tag) {
        return None;
    }
    let inner = raw_inner.trim_matches(['\r', '\n']);
    let unescaped = if inner.contains("pasted_content") {
        inner
            .replace("<\\pasted_content ", "<pasted_content ")
            .replace("<\\pasted_content>", "<pasted_content>")
            .replace("<\\/pasted_content ", "</pasted_content ")
            .replace("<\\/pasted_content>", "</pasted_content>")
            .replace("</\\pasted_content ", "</pasted_content ")
            .replace("</\\pasted_content>", "</pasted_content>")
    } else {
        inner.to_string()
    };
    Some(unescaped)
}

const PEER_MESSAGE_OPEN: &str = "Another Claude session sent a message:";
const PEER_MESSAGE_FOOTER: &str = "\n\nThis came from another Claude session";

/// Whether the peer-session wrapper begins at the start of the supplied text.
pub fn starts_peer_message(text: &str) -> bool {
    text.starts_with(PEER_MESSAGE_OPEN)
}

/// The body inside a peer-session wrapper. The last footer occurrence ends the body.
pub fn peer_message_body(text: &str) -> Option<&str> {
    let body = text.strip_prefix(PEER_MESSAGE_OPEN)?.trim();
    Some(match body.rfind(PEER_MESSAGE_FOOTER) {
        Some(footer) => body[..footer].trim(),
        None => body,
    })
}

/// Spellings of the `<agent-message ...>` open tag: plain, and backslash-escaped.
const AGENT_MESSAGE_OPEN_TAGS: [&str; 2] = ["<agent-message", "<\\agent-message"];
/// Spellings of the `</agent-message>` close tag: plain, and the two backslash-escaped forms.
const AGENT_MESSAGE_CLOSE_TAGS: [&str; 3] = [
    "</agent-message>",
    "<\\/agent-message>",
    "</\\agent-message>",
];
/// Opening bracket of a subagent hand-back report.
const SUBAGENT_REPORT_OPEN: &str = "[Subagent ";
/// Last line of the boilerplate header in front of a subagent hand-back report.
const SUBAGENT_REPORT_HEADER_END: &str = "The report follows:";
/// The boilerplate header is short; a later occurrence of its last line is report text.
const SUBAGENT_REPORT_HEADER_MAX_BYTES: usize = 1024;

/// The text after an `<agent-message ...>` open tag (either spelling), when `text` starts
/// with one. The tag name must end at whitespace or `>`, so `<agent-messages>` is no tag.
fn strip_agent_message_open_tag(text: &str) -> Option<&str> {
    let text = text.trim_start();
    AGENT_MESSAGE_OPEN_TAGS.iter().find_map(|tag| {
        let rest = text.strip_prefix(tag)?;
        if !rest.starts_with(|c: char| c.is_whitespace() || c == '>') {
            return None;
        }
        Some(&rest[rest.find('>')? + 1..])
    })
}

/// Whether `text` opens a subagent hand-back. The marker must be at the START of the
/// text (after the optional `Another Claude session sent a message:` wrapper, which the
/// caller strips first): an `<agent-message` open tag or a `[Subagent ` bracket. A
/// marker anywhere later is ordinary prose, such as an operator quoting a hand-back, and
/// never reclassifies the turn.
pub fn starts_subagent_handback(text: &str) -> bool {
    let text = text.trim_start();
    strip_agent_message_open_tag(text).is_some() || text.starts_with(SUBAGENT_REPORT_OPEN)
}

/// The report body of a subagent hand-back: the `<agent-message ...>` open tag, the
/// `</agent-message>` close tag and the `[Subagent hand-back] ... The report follows:`
/// header are removed. A header without its `The report follows:` line is kept.
/// Call after recognizing the hand-back with [`starts_subagent_handback`].
pub fn subagent_handback_body(text: &str) -> &str {
    let mut body = text.trim();
    if let Some(after_tag) = strip_agent_message_open_tag(body) {
        body = after_tag.trim();
    }
    for tag in AGENT_MESSAGE_CLOSE_TAGS {
        if let Some(before_tag) = body.strip_suffix(tag) {
            body = before_tag.trim_end();
            break;
        }
    }
    if body.starts_with(SUBAGENT_REPORT_OPEN)
        && let Some(at) = body.find(SUBAGENT_REPORT_HEADER_END)
        && at < SUBAGENT_REPORT_HEADER_MAX_BYTES
    {
        body = body[at + SUBAGENT_REPORT_HEADER_END.len()..].trim();
    }
    body
}

/// How a tag's text is found in a string.
enum TagText<'a> {
    Absent,
    /// An open tag with no close tag after it.
    Unterminated,
    Closed(&'a str),
}

/// The text between the first `<tag>` and the next `</tag>`. One forward search per tag.
fn tag_text<'a>(text: &'a str, tag: &str) -> TagText<'a> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let Some(start) = text.find(&open) else {
        return TagText::Absent;
    };
    let inner = &text[start + open.len()..];
    match inner.find(&close) {
        Some(end) => TagText::Closed(&inner[..end]),
        None => TagText::Unterminated,
    }
}

/// The command a Claude Code slash-command wrapper stands for, such as `/compact` or
/// `/compact focus on auth`. Claude Code records `<command-name>/compact</command-name>
/// <command-message>compact</command-message><command-args></command-args>` as a user
/// turn. `None` when the text does not START with a `<command-name>` or `<command-message>`
/// tag (so prose that only quotes the tag stays as written), or when a tag it needs is
/// unterminated or empty.
pub fn slash_command_text(text: &str) -> Option<String> {
    let text = text.trim_start();
    if !(text.starts_with("<command-name>") || text.starts_with("<command-message>")) {
        return None;
    }
    let name = match tag_text(text, "command-name") {
        TagText::Closed(name) if !name.trim().is_empty() => name.trim().to_string(),
        TagText::Unterminated => return None,
        _ => match tag_text(text, "command-message") {
            TagText::Closed(message) if !message.trim().is_empty() => {
                let message = message.trim();
                if message.starts_with('/') {
                    message.to_string()
                } else {
                    format!("/{message}")
                }
            }
            _ => return None,
        },
    };
    match tag_text(text, "command-args") {
        TagText::Unterminated => None,
        TagText::Closed(args) if !args.trim().is_empty() => Some(format!("{name} {}", args.trim())),
        TagText::Closed(_) | TagText::Absent => Some(name),
    }
}

#[cfg(test)]
mod tests {
    use super::strip_outer_pasted_content_wrapper;

    #[test]
    fn outer_paste_preserves_inner_horizontal_whitespace_and_unescapes_nested_same_id() {
        let wrapped = concat!(
            "\u{2003}<pasted_content id=\"雪-星\">\r\n",
            " \t<\\pasted_content id=\"雪-星\">波</\\pasted_content id=\"雪-星\"> \t\r\n",
            "</pasted_content id=\"雪-星\">\u{2003}",
        );
        assert_eq!(
            strip_outer_pasted_content_wrapper(wrapped).as_deref(),
            Some(" \t<pasted_content id=\"雪-星\">波</pasted_content id=\"雪-星\"> \t"),
        );
    }
}
