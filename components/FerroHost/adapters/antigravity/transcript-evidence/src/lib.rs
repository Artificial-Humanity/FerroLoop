//! Native Antigravity transcript roles, text, hydration, step-index, and usage evidence.

use std::{fs, path::Path};

use serde_json::Value;

mod hydration;
mod system_message;
mod usage_replay;

pub use hydration::{has_truncation_marker, hydrate_truncated_turns};
pub use system_message::{
    MessageEnvelope, SystemMessageBlock, message_envelope, system_message_block,
};
pub use usage_replay::UsageReplayCursor;

/// Map an exact native transcript `type` tag to its display role.
pub fn display_role_for_type(record_type: &str) -> Option<&'static str> {
    match record_type {
        "USER_INPUT" => Some("user"),
        "PLANNER_RESPONSE" => Some("assistant"),
        "GENERIC" | "TOOL_RESULT" => Some("tool"),
        "SYSTEM" | "SYSTEM_MESSAGE" => Some("system"),
        _ => None,
    }
}

/// Map a native role or source alias after the caller trims and ASCII-lowercases it.
pub fn display_role_alias(normalized: &str) -> Option<&'static str> {
    match normalized {
        "user_explicit" => Some("user"),
        "planner_response" => Some("assistant"),
        "system_message" => Some("system"),
        _ => None,
    }
}

/// Native record kinds used as evidence by the bounded identity scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityRecordKind {
    UserInput,
    PlannerResponse,
    ToolOutput,
}

/// Recognize only the native record tags and historical spellings used by that scan.
pub fn identity_record_kind(record_type: &str) -> Option<IdentityRecordKind> {
    match record_type {
        "USER_INPUT" => Some(IdentityRecordKind::UserInput),
        "PLANNER_RESPONSE" | "planner_response" => Some(IdentityRecordKind::PlannerResponse),
        "GENERIC" | "generic" | "TOOL_RESULT" => Some(IdentityRecordKind::ToolOutput),
        _ => None,
    }
}

/// Recognize the visible tool output header after leading whitespace.
pub fn starts_with_tool_output_header(text: &str) -> bool {
    text.trim_start().starts_with("Created At:")
}

/// What the native wrappers indicate about the unwrapped text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrapperKind {
    Content,
    Ephemeral,
    NoOperatorText,
}

#[derive(Debug, PartialEq, Eq)]
pub struct WrappedText {
    pub content: String,
    pub kind: WrapperKind,
}

const WRAPPER_TAGS: [&str; 5] = [
    "user_request",
    "additional_metadata",
    "ephemeral_message",
    "user_settings_change",
    "context_summary",
];

/// Decode leading Antigravity wrappers. A tag quoted after ordinary text has no effect.
pub fn inspect_wrapper(text: &str) -> Option<WrappedText> {
    let head = text.trim_start();
    if !starts_with_wrapper(head) {
        return None;
    }

    // Classify the raw envelope before removing any metadata. It can contain an
    // ephemeral block that the display text does not keep. The summary rule counts
    // any request opener, even one quoted in a summary or lacking a close tag.
    let (from_ephemeral, summary_only) = {
        let lowercase = head.to_ascii_lowercase();
        let from_ephemeral = lowercase
            .split_once("<ephemeral_message>")
            .is_some_and(|(_, rest)| rest.contains("</ephemeral_message>"));
        let summary_only =
            lowercase.starts_with("<context_summary>") && !lowercase.contains("<user_request>");
        (from_ephemeral, summary_only)
    };

    let mut unwrapped = replace_blocks(text, "additional_metadata", |_| "");
    // Remove settings and summaries before looking for the request they might quote.
    unwrapped = replace_blocks(&unwrapped, "user_settings_change", |_| "");
    unwrapped = replace_blocks(&unwrapped, "context_summary", |_| "");
    unwrapped = replace_blocks(&unwrapped, "user_request", str::trim);
    unwrapped = replace_blocks(&unwrapped, "ephemeral_message", str::trim);
    let content = collapse_blank_runs(&unwrapped).trim().to_string();

    let kind = if content.is_empty() || summary_only {
        WrapperKind::NoOperatorText
    } else if from_ephemeral {
        WrapperKind::Ephemeral
    } else {
        WrapperKind::Content
    };
    Some(WrappedText { content, kind })
}

/// Recognize the visible Antigravity notice prefix in caller-trimmed text.
pub fn is_notice(text: &str) -> bool {
    text.starts_with("[Notice] ")
}

fn starts_with_wrapper(head: &str) -> bool {
    let bytes = head.as_bytes();
    WRAPPER_TAGS.iter().any(|tag| {
        bytes.len() >= tag.len() + 2
            && bytes[0] == b'<'
            && bytes[1..=tag.len()].eq_ignore_ascii_case(tag.as_bytes())
            && bytes[tag.len() + 1] == b'>'
    })
}

/// Replace each complete block, ignoring ASCII case and ending at the first close.
/// An opening tag with no closing tag is left as it is.
fn replace_blocks(text: &str, tag: &str, replace: impl Fn(&str) -> &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    // ASCII lowercasing keeps byte offsets, so indexes are valid in both strings.
    let lowered = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(rel_open) = lowered[cursor..].find(&open) {
        let open_at = cursor + rel_open;
        let inner_at = open_at + open.len();
        let Some(rel_close) = lowered[inner_at..].find(&close) else {
            break;
        };
        let close_at = inner_at + rel_close;
        out.push_str(&text[cursor..open_at]);
        out.push_str(replace(&text[inner_at..close_at]));
        cursor = close_at + close.len();
    }
    out.push_str(&text[cursor..]);
    out
}

fn collapse_blank_runs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = 0;
    for ch in text.chars() {
        if ch == '\n' {
            run += 1;
            if run <= 2 {
                out.push(ch);
            }
        } else {
            run = 0;
            out.push(ch);
        }
    }
    out
}

/// Only numeric, nonnegative integer step indexes identify transcript steps.
pub fn step_index(row: &Value) -> Option<u64> {
    row.get("step_index").and_then(Value::as_u64)
}

/// Keep the first physical row of a reset transcript only when it is step zero.
/// Preserve the row's text and terminate it with a single LF.
pub fn reset_transcript_content(raw: &str) -> String {
    let Some(line) = raw.lines().next() else {
        return String::new();
    };
    let row = serde_json::from_str::<Value>(line.trim()).ok();
    if row.as_ref().and_then(step_index) == Some(0) {
        format!("{line}\n")
    } else {
        String::new()
    }
}

/// Rewind the selected compact and full transcripts after a successful cascade reset.
/// Check compact first, following symlinks to files. Stop on the first read or write error.
pub fn rewind_transcript_files(compact: &Path, full: &Path) -> Result<(), String> {
    for path in [compact, full] {
        if path.is_file() {
            let raw = fs::read_to_string(path)
                .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
            fs::write(path, reset_transcript_content(&raw))
                .map_err(|err| format!("failed to truncate {}: {err}", path.display()))?;
        }
    }
    Ok(())
}

pub struct UsageEvidence<'a> {
    pub step_index: Option<u64>,
    pub kind: UsageKind<'a>,
}

pub enum UsageKind<'a> {
    PlannerResponse(PlannerUsage<'a>),
    Other {
        has_token_fields: bool,
        generic_result: Option<GenericResult<'a>>,
    },
}

pub struct PlannerUsage<'a> {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub model: Option<&'a str>,
    pub created_at: Option<&'a Value>,
}

/// Link fields from a native `GENERIC` result. Examine the launch timestamp
/// before decoding its JSON result body, then examine the parent separately.
pub struct GenericResult<'a> {
    content: &'a str,
}

impl GenericResult<'_> {
    pub fn launch_created_at(&self) -> Option<&str> {
        self.content.lines().next()?.strip_prefix("Created At: ")
    }

    pub fn launch_conversation_id(&self) -> Option<String> {
        let (_, object) = self
            .content
            .split_once("Created the following subagent:\n")?;
        // The first JSON value must decode in full. The result can have trailing prose.
        let Value::Object(mut result) = serde_json::Deserializer::from_str(object.trim_start())
            .into_iter::<Value>()
            .next()?
            .ok()?
        else {
            return None;
        };
        match result.remove("conversationId")? {
            Value::String(id) => Some(id),
            _ => None,
        }
    }

    pub fn parent_conversation_id(&self) -> Option<&str> {
        let (_, suffix) = self.content.split_once("Message sent to \"")?;
        Some(suffix.split_once('"').map_or(suffix, |(id, _)| id))
    }
}

/// Decode native row fields before the caller applies usage and replay policy.
pub fn decode_usage(row: &Value) -> UsageEvidence<'_> {
    let token_fields = [
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
    ]
    .map(|key| row.get(key));
    let kind = match row.get("type").and_then(Value::as_str) {
        Some("PLANNER_RESPONSE") => {
            let [input, output, cache_read, cache_write] =
                token_fields.map(|field| field.and_then(Value::as_u64));
            UsageKind::PlannerResponse(PlannerUsage {
                input,
                output,
                cache_read,
                cache_write,
                model: row.get("model").and_then(Value::as_str),
                created_at: row.get("created_at"),
            })
        }
        kind => UsageKind::Other {
            has_token_fields: token_fields.iter().any(Option::is_some),
            generic_result: if kind == Some("GENERIC") {
                row.get("content")
                    .and_then(Value::as_str)
                    .map(|content| GenericResult { content })
            } else {
                None
            },
        },
    };
    UsageEvidence {
        kind,
        step_index: step_index(row),
    }
}

/// Check for an unescaped row marker anywhere in the raw line before parsing JSON.
pub fn has_rate_limit_row_marker(line: &str) -> bool {
    line.contains("ERROR_MESSAGE") || line.contains("PLANNER_RESPONSE")
}

/// The effect of an Antigravity transcript row on current rate-limit evidence.
#[derive(Debug, PartialEq, Eq)]
pub enum RateLimitObservation<'a> {
    Unchanged,
    Cleared,
    Reported {
        reason: &'a str,
        timestamp: Option<&'a Value>,
    },
}

/// Decode rate-limit evidence using the caller's reason classifier.
pub fn decode_rate_limit<'a>(
    row: &'a Value,
    is_rate_text: impl Fn(&str) -> bool,
) -> RateLimitObservation<'a> {
    match row.get("type").and_then(Value::as_str) {
        Some("PLANNER_RESPONSE") => RateLimitObservation::Cleared,
        Some("ERROR_MESSAGE") => match row.get("error").and_then(Value::as_str) {
            Some(reason) if is_rate_text(reason) => RateLimitObservation::Reported {
                reason,
                timestamp: row.get("created_at"),
            },
            _ => RateLimitObservation::Unchanged,
        },
        _ => RateLimitObservation::Unchanged,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepObservation {
    pub index: u64,
    pub rewound: bool,
}

/// Tracks step indexes even in rows with no displayable content or token usage.
#[derive(Debug, Default)]
pub struct StepSequence {
    previous: Option<u64>,
}

impl StepSequence {
    pub fn observe(&mut self, row: &Value) -> Option<StepObservation> {
        let index = step_index(row)?;
        // Repeated step 0 or 1 starts a rewind. Higher repeats can be an update
        // to the same step, such as a command moving to the background.
        let rewound = self
            .previous
            .replace(index)
            .is_some_and(|prev| index < prev || (index <= 1 && index == prev));
        Some(StepObservation { index, rewound })
    }
}

/// Return the latest positive planner context count in the current step segment.
pub fn latest_planner_context_tokens(raw: &str) -> Option<u64> {
    let lines: Vec<&str> = raw.lines().collect();
    let mut steps = StepSequence::default();
    let mut segment_start = 0usize;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if steps.observe(&val).is_some_and(|step| step.rewound) {
            segment_start = index;
        }
    }

    let mut latest = None;
    for line in lines.iter().skip(segment_start) {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.contains("PLANNER_RESPONSE") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if val.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
            continue;
        }
        let used_tokens = context_token_count(val.get("input_tokens"))
            .saturating_add(context_token_count(val.get("cache_read_tokens")))
            .saturating_add(context_token_count(val.get("output_tokens")));
        if used_tokens > 0 {
            latest = Some(used_tokens);
        }
    }
    latest
}

fn context_token_count(value: Option<&Value>) -> u64 {
    // Preserve the numeric conversion used by the transcript context display.
    value
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_i64().map(|n| n as f64))
                .or_else(|| value.as_u64().map(|n| n as f64))
        })
        .map(|n| n.max(0.0) as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn identity_tags_and_tool_header_keep_distinct_exact_spellings() {
        use IdentityRecordKind::*;

        for (tag, expected) in [
            ("USER_INPUT", Some(UserInput)),
            ("user_input", None),
            ("user_explicit", None),
            ("PLANNER_RESPONSE", Some(PlannerResponse)),
            ("planner_response", Some(PlannerResponse)),
            ("Planner_Response", None),
            ("GENERIC", Some(ToolOutput)),
            ("generic", Some(ToolOutput)),
            ("TOOL_RESULT", Some(ToolOutput)),
            ("tool_result", None),
            (" PLANNER_RESPONSE", None),
            ("SYSTEM_MESSAGE", None),
        ] {
            assert_eq!(identity_record_kind(tag), expected, "{tag:?}");
        }
        assert!(starts_with_tool_output_header("\u{2003}Created At:"));
        assert!(!starts_with_tool_output_header("created At:"));
        assert!(!starts_with_tool_output_header("x Created At:"));
    }

    #[test]
    fn rate_limit_marker_checks_the_raw_line() {
        assert!(has_rate_limit_row_marker(r#"{"type":"ERROR_MESSAGE"}"#));
        assert!(has_rate_limit_row_marker(r#"{"type":"PLANNER_RESPONSE"}"#));
        assert!(!has_rate_limit_row_marker(
            r#"{"type":"\u0045RROR_MESSAGE"}"#
        ));
        assert!(!has_rate_limit_row_marker(
            r#"{"type":"\u0050LANNER_RESPONSE"}"#
        ));
        assert!(has_rate_limit_row_marker(
            r#"{"type":"\u0045RROR_MESSAGE","content":"PLANNER_RESPONSE"}"#
        ));
    }

    #[test]
    fn rate_limit_observation_keeps_raw_evidence_and_only_clears_on_planner_response() {
        let row = json!({
            "type":"ERROR_MESSAGE",
            "error":" 429 rate limit\n",
            "created_at":{"unexpected":true},
        });
        let is_rate_text = |reason: &str| reason.contains("429");
        assert_eq!(
            decode_rate_limit(&row, is_rate_text),
            RateLimitObservation::Reported {
                reason: " 429 rate limit\n",
                timestamp: row.get("created_at"),
            },
        );
        assert_eq!(
            decode_rate_limit(&json!({"type":"PLANNER_RESPONSE","error":[]}), is_rate_text),
            RateLimitObservation::Cleared,
        );
        for row in [
            json!({"type":"ERROR_MESSAGE","error":["429"]}),
            json!({"type":"ERROR_MESSAGE","error":"disk full"}),
            json!({"type":"error_message","error":"429"}),
            json!({"type":["ERROR_MESSAGE"],"error":"429"}),
            json!(["ERROR_MESSAGE", "429"]),
        ] {
            assert_eq!(
                decode_rate_limit(&row, is_rate_text),
                RateLimitObservation::Unchanged,
            );
        }
    }

    #[test]
    fn wrapper_classification_uses_the_original_envelope() {
        let inspect = |text| inspect_wrapper(text).unwrap();
        assert_eq!(
            inspect("<CONTEXT_SUMMARY>done</CONTEXT_SUMMARY> tail"),
            WrappedText {
                content: "tail".into(),
                kind: WrapperKind::NoOperatorText,
            }
        );
        assert_eq!(
            inspect("<CONTEXT_SUMMARY>quoted <USER_REQUEST></CONTEXT_SUMMARY> tail").kind,
            WrapperKind::Content
        );
        assert_eq!(
            inspect("<ADDITIONAL_METADATA><EPHEMERAL_MESSAGE>hidden</EPHEMERAL_MESSAGE></ADDITIONAL_METADATA>  🦀 ").kind,
            WrapperKind::Ephemeral
        );
        assert_eq!(
            inspect("<EPHEMERAL_MESSAGE>incomplete").kind,
            WrapperKind::Content
        );
        assert!(inspect_wrapper("quoted <USER_REQUEST>text</USER_REQUEST>").is_none());
    }

    #[test]
    fn reset_transcript_preserves_only_a_step_zero_first_row() {
        let first = " \t{\"type\":\"USER_INPUT\",\"step_index\":0,\"content\":\"🦀\"} \t";
        assert_eq!(reset_transcript_content(first), format!("{first}\n"));
        assert_eq!(
            reset_transcript_content(&format!("{first}\r\n{{\"step_index\":2}}\r\n")),
            format!("{first}\n")
        );
        for other_first in [
            "",
            " ",
            "malformed",
            r#"{}"#,
            r#"{"step_index":"0"}"#,
            r#"{"step_index":0.0}"#,
            r#"{"step_index":-1}"#,
            r#"{"step_index":1}"#,
        ] {
            assert_eq!(
                reset_transcript_content(&format!("{other_first}\n{first}\n")),
                "",
                "first row: {other_first:?}"
            );
        }
        assert_eq!(reset_transcript_content(""), "");
    }

    #[test]
    fn steps_only_rewind_at_a_decrease_or_repeated_zero_or_one() {
        let mut sequence = StepSequence::default();
        for (index, rewound) in [
            (0, false),
            (1, false),
            (1, true),
            (12, false),
            (12, false),
            (0, true),
            (0, true),
        ] {
            assert_eq!(sequence.observe(&json!({"step_index": "0"})), None);
            assert_eq!(
                sequence.observe(&json!({"step_index": index})),
                Some(StepObservation { index, rewound })
            );
        }
    }

    #[test]
    fn usage_fields_keep_key_presence_separate_from_unsigned_counters() {
        let row = json!({
            "type": "PLANNER_RESPONSE",
            "step_index": "1",
            "input_tokens": u64::MAX,
            "output_tokens": -1,
            "cache_read_tokens": 1.5,
            "cache_write_tokens": "0",
            "model": " unfiltered ",
            "created_at": 123.5,
        });
        let evidence = decode_usage(&row);
        assert_eq!(evidence.step_index, None);
        let UsageKind::PlannerResponse(usage) = evidence.kind else {
            panic!("expected a planner response");
        };
        assert_eq!(usage.input, Some(u64::MAX));
        assert_eq!(usage.output, None);
        assert_eq!(usage.cache_read, None);
        assert_eq!(usage.cache_write, None);
        assert_eq!(usage.model, Some(" unfiltered "));
        assert_eq!(usage.created_at, row.get("created_at"));

        for (row, expected) in [
            (json!({"type": "FUTURE", "input_tokens": null}), true),
            (
                json!({"type": "planner_response", "cache_write_tokens": []}),
                true,
            ),
            (
                json!({"type": "FUTURE", "usage": {"input_tokens": 2}}),
                false,
            ),
        ] {
            assert!(matches!(
                decode_usage(&row).kind,
                UsageKind::Other { has_token_fields, generic_result: None }
                    if has_token_fields == expected
            ));
        }
    }

    #[test]
    fn planner_context_tokens_keep_native_numeric_and_row_rules() {
        let raw = concat!(
            r#"{"step_index":3,"type":"PLANNER_RESPONSE","input_tokens":9007199254740993}"#,
            "\n",
            r#"{"step_index":4,"type":"PLANNER_RESPONSE","input_tokens":-80,"cache_read_tokens":4.9,"output_tokens":3.9,"cache_write_tokens":400}"#,
            "\n",
            r#"{"step_index":4,"type":"PLANNER_RESPONSE","input_tokens":"100","output_tokens":0.9,"cache_write_tokens":100}"#,
            "\n",
            r#"{"step_index":5,"type":"planner_response","content":"PLANNER_RESPONSE","input_tokens":200}"#,
            "\n",
            r#"{"step_index":6,"type":"PLANNER_RESPONS\u0045","input_tokens":200}"#,
            "\n",
            "{\"type\":\"PLANNER_RESPONSE\",\"input_tokens\":\n",
        );
        assert_eq!(latest_planner_context_tokens(raw), Some(7));
        assert_eq!(
            latest_planner_context_tokens(raw.lines().next().unwrap()),
            Some(9_007_199_254_740_992)
        );

        let overflow = r#"{"type":"PLANNER_RESPONSE","input_tokens":1e25,"cache_read_tokens":2,"output_tokens":9}"#;
        assert_eq!(latest_planner_context_tokens(overflow), Some(u64::MAX));

        let rewind = format!("{raw}{{\"step_index\":1,\"type\":\"USER_INPUT\"}}\n");
        assert_eq!(latest_planner_context_tokens(&rewind), None);
    }

    #[test]
    fn generic_links_use_strict_first_json_and_raw_parent_text() {
        for (content, launch, parent) in [
            (
                "Created At: raw time\r\nCreated the following subagent:\n\u{2003}{\"conversationId\":\"\\u0069d\"}Message sent to \"parent\". Message sent to \"second\"",
                Some("id"),
                Some("parent"),
            ),
            (
                "Created At: raw time\nCreated the following subagent:\n{\"conversationId\":\"id\",} {\"conversationId\":\"second\"}Message sent to \"unclosed",
                None,
                Some("unclosed"),
            ),
            (
                "Created At: raw time\nCreated the following subagent:\n[{}] {\"conversationId\":\"second\"}",
                None,
                None,
            ),
        ] {
            let row = json!({"type": "GENERIC", "content": content, "step_index": 2});
            let evidence = decode_usage(&row);
            assert_eq!(evidence.step_index, Some(2));
            let UsageKind::Other {
                generic_result: Some(result),
                ..
            } = evidence.kind
            else {
                panic!("expected a generic result");
            };
            assert_eq!(result.launch_created_at(), Some("raw time"));
            assert_eq!(result.launch_conversation_id().as_deref(), launch);
            assert_eq!(result.parent_conversation_id(), parent);
        }
    }
}
