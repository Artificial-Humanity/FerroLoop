//! Native Grok transcript reasoning summaries and user-labelled text.

use serde_json::Value;

/// Read nonblank summary fragments in their original order, preserving whitespace.
pub fn reasoning_summary_parts(row: &Value) -> impl Iterator<Item = &str> {
    let summary = if row.get("type").and_then(Value::as_str) == Some("reasoning") {
        row.get("summary").and_then(Value::as_array)
    } else {
        None
    };
    summary
        .into_iter()
        .flatten()
        .filter_map(|item| {
            item.as_str()
                .or_else(|| item.get("text").and_then(Value::as_str))
        })
        .filter(|text| !text.trim().is_empty())
}

/// Grok records harness instructions and actual prompts with the same role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserText<'a> {
    Plain,
    Scaffolding,
    WrappedQuery(&'a str),
}

const SCAFFOLDING_OPENERS: [&str; 4] =
    ["<user_info>", "<rules>", "<user_rules", "<system-reminder>"];

fn starts_with_scaffolding(text: &str) -> bool {
    SCAFFOLDING_OPENERS.iter().any(|tag| text.starts_with(tag))
}

/// Recognize a leading Grok envelope. A bare tag inside other text stays plain.
pub fn classify_user_text(content: &str) -> UserText<'_> {
    const OPEN: &str = "<user_query>";
    const CLOSE: &str = "</user_query>";
    let trimmed = content.trim();
    if starts_with_scaffolding(trimmed) && !trimmed.contains(OPEN) {
        return UserText::Scaffolding;
    }

    let after_notice = trimmed
        .strip_prefix("The user sent a message while you were working:\n")
        .or_else(|| trimmed.strip_prefix("The user sent a message while you were working:\r\n"))
        .unwrap_or(trimmed)
        .trim_start();
    let inner = if let Some(inner) = after_notice.strip_prefix(OPEN) {
        inner
    } else if starts_with_scaffolding(after_notice)
        && let Some(at) = after_notice.rfind(OPEN)
    {
        // A combined scaffolding and prompt row uses the last query opener.
        &after_notice[at + OPEN.len()..]
    } else {
        return UserText::Plain;
    };

    // A truncated block has no close tag and keeps the rest of the text.
    let body = match inner.rfind(CLOSE) {
        Some(at) => &inner[..at],
        None => inner,
    };
    UserText::WrappedQuery(body.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_tags_are_case_sensitive_and_depend_on_the_leading_text() {
        for text in [
            "<USER_QUERY>upper</USER_QUERY>",
            "quoted <user_query>body</user_query>",
            "The user sent a message while you were working:\n<rules>as text</rules>",
        ] {
            assert_eq!(classify_user_text(text), UserText::Plain);
        }
        assert_eq!(
            classify_user_text(" \n<user_rules trailing"),
            UserText::Scaffolding
        );
    }

    #[test]
    fn selects_the_query_and_preserves_its_internal_bytes() {
        assert_eq!(
            classify_user_text(
                "The user sent a message while you were working:\r\n<rules>r</rules>\n<user_query>old</user_query><user_query> 𐍈\r\ncafé "
            ),
            UserText::WrappedQuery("𐍈\r\ncafé")
        );
        assert_eq!(
            classify_user_text("<user_query> first </user_query><user_query> second </user_query>"),
            UserText::WrappedQuery("first </user_query><user_query> second")
        );
    }
}
