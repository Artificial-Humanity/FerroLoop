//! Native usage, rate-limit, permission-mode, and display evidence from Claude transcripts.

use serde_json::Value;

pub mod display;

/// Whether the row is marked as metadata by an explicit Boolean flag.
pub fn is_meta(row: &Value) -> bool {
    row.get("isMeta").and_then(Value::as_bool) == Some(true)
}

/// Whether the row is marked as a sidechain by an explicit Boolean flag.
pub fn is_sidechain(row: &Value) -> bool {
    row.get("isSidechain").and_then(Value::as_bool) == Some(true)
}

/// The native agent name and custom title in recorded order, when they are strings.
pub fn recorded_agent_names(row: &Value) -> [Option<&str>; 2] {
    [
        row.get("agentName").and_then(Value::as_str),
        row.get("customTitle").and_then(Value::as_str),
    ]
}

/// Read the newest positive context count, including output tokens on usage rows.
///
/// A compaction boundary reports only its post-compaction count. If it lacks a
/// positive count, continue to an earlier row even when this row has message usage.
pub fn latest_context_used_tokens(jsonl: &str) -> Option<u64> {
    for line in jsonl.lines().rev().map(str::trim) {
        if !(line.contains("\"usage\"")
            || line.contains("compact_boundary")
            || line.contains("compactMetadata"))
        {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if is_sidechain(&row) {
            continue;
        }
        let tokens = if row.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
            row.pointer("/compactMetadata/postTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0)
        } else if let Some(usage) = row.pointer("/message/usage") {
            let counter = |key| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
            counter("input_tokens")
                .saturating_add(counter("cache_creation_input_tokens"))
                .saturating_add(counter("cache_read_input_tokens"))
                .saturating_add(counter("output_tokens"))
        } else {
            0
        };
        if tokens > 0 {
            return Some(tokens);
        }
    }
    None
}

/// Read the newest stated permission mode in the supplied JSONL.
///
/// Invalid JSON and sidechain rows are skipped. A non-string value on the newest
/// stating row masks any older report.
pub fn latest_permission_mode(jsonl: &str) -> Option<String> {
    jsonl
        .lines()
        .rev()
        .find_map(|line| {
            if !line.contains("\"permissionMode\"") {
                return None;
            }
            let row: Value = serde_json::from_str(line.trim()).ok()?;
            if is_sidechain(&row) {
                return None;
            }
            Some(row.get("permissionMode")?.as_str().map(ToOwned::to_owned))
        })
        .flatten()
}

/// Evidence classification for an already parsed transcript row.
#[derive(Debug, PartialEq, Eq)]
pub enum AssistantUsage<'a> {
    OtherRow,
    MissingUsage,
    Observed(UsageObservation<'a>),
}

/// The raw message identifier, model label, and optional unsigned counters.
#[derive(Debug, PartialEq, Eq)]
pub struct UsageObservation<'a> {
    pub message_id: Option<&'a str>,
    pub model: Option<&'a str>,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
}

/// Read usage evidence from a Claude assistant row.
pub fn decode_assistant_usage(row: &Value) -> AssistantUsage<'_> {
    if row.get("type").and_then(Value::as_str) != Some("assistant") {
        return AssistantUsage::OtherRow;
    }
    let Some(message) = row.get("message") else {
        return AssistantUsage::MissingUsage;
    };
    let Some(usage) = message.get("usage").filter(|usage| usage.is_object()) else {
        return AssistantUsage::MissingUsage;
    };
    let counter = |key| usage.get(key).and_then(Value::as_u64);
    AssistantUsage::Observed(UsageObservation {
        message_id: message.get("id").and_then(Value::as_str),
        model: message.get("model").and_then(Value::as_str),
        input: counter("input_tokens"),
        output: counter("output_tokens"),
        cache_read: counter("cache_read_input_tokens"),
        cache_write: counter("cache_creation_input_tokens"),
    })
}

/// The effect of a Claude transcript row on the current rate-limit evidence.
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
    let reason = match row.get("type").and_then(Value::as_str) {
        Some("assistant") => match row.get("error") {
            None | Some(Value::Null) => return RateLimitObservation::Cleared,
            Some(Value::String(text)) if is_rate_text(text) => Some(text.as_str()),
            Some(_) => None,
        },
        Some("system" | "api-request") => first_rate_string(row, 0, &is_rate_text),
        _ => None,
    };
    match reason {
        Some(reason) => RateLimitObservation::Reported {
            reason,
            timestamp: row.get("timestamp"),
        },
        None => RateLimitObservation::Unchanged,
    }
}

fn first_rate_string<'a>(
    value: &'a Value,
    depth: usize,
    is_rate_text: &impl Fn(&str) -> bool,
) -> Option<&'a str> {
    if depth > 4 {
        return None;
    }
    match value {
        Value::String(text) if text.len() <= 500 && is_rate_text(text) => Some(text),
        Value::Object(map) => map.iter().find_map(|(key, child)| {
            if matches!(
                key.as_str(),
                "uuid"
                    | "sessionId"
                    | "parentUuid"
                    | "cwd"
                    | "timestamp"
                    | "requestDigest"
                    | "shapeHash"
                    | "id"
            ) {
                return None;
            }
            first_rate_string(child, depth + 1, is_rate_text)
        }),
        Value::Array(items) => items
            .iter()
            .take(8)
            .find_map(|item| first_rate_string(item, depth + 1, is_rate_text)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_count_respects_raw_markers_and_compaction_precedence() {
        let mixed = concat!(
            r#"{"type":"user","message":{"usage":{"input_tokens":10,"cache_creation_input_tokens":4,"cache_read_input_tokens":3,"output_tokens":2}}}"#,
            "\n",
            r#"{"isSidechain":true,"message":{"usage":{"input_tokens":100}}}"#,
            "\n",
            r#"{"subtype":"compact_boundary","compactMetadata":{"postTokens":0},"message":{"usage":{"input_tokens":200}}}"#,
            "\n",
            r#"{"message":{"us\u0061ge":{"input_tokens":300}}}"#,
            "\n",
            "not JSON",
        );
        assert_eq!(latest_context_used_tokens(mixed), Some(19));
        assert_eq!(
            latest_context_used_tokens(
                r#"{"type":"user","isSidechain":"true","subtype":"compact_boundary","compactMetadata":{"postTokens":91},"message":{"usage":{"input_tokens":200}}}"#,
            ),
            Some(91),
        );
        assert_eq!(
            latest_context_used_tokens(
                r#"{"message":{"usage":{"input_tokens":18446744073709551615,"output_tokens":33}}}"#,
            ),
            Some(u64::MAX),
        );
        assert_eq!(
            latest_context_used_tokens(
                r#"{"message":{"usage":{"input_tokens":-1,"cache_creation_input_tokens":1.5,"output_tokens":"4"}}}"#,
            ),
            None,
        );
    }
    use serde_json::json;

    #[test]
    fn assistant_usage_keeps_raw_text_and_exact_unsigned_counters() {
        let row = json!({"type": "assistant", "message": {
            "id": " msg:1 ",
            "model": " native label ",
            "usage": {
                "input_tokens": 0,
                "output_tokens": u64::MAX,
                "cache_read_input_tokens": 1.5,
                "cache_creation_input_tokens": 7,
            },
        }});
        assert_eq!(
            decode_assistant_usage(&row),
            AssistantUsage::Observed(UsageObservation {
                message_id: Some(" msg:1 "),
                model: Some(" native label "),
                input: Some(0),
                output: Some(u64::MAX),
                cache_read: None,
                cache_write: Some(7),
            }),
        );
    }

    #[test]
    fn assistant_usage_distinguishes_partial_and_other_rows() {
        for row in [
            json!({"type": "assistant"}),
            json!({"type": "assistant", "message": {"usage": null}}),
            json!({"type": "assistant", "message": {"usage": []}}),
        ] {
            assert_eq!(decode_assistant_usage(&row), AssistantUsage::MissingUsage);
        }
        let other = json!({"type": "Assistant", "message": {"usage": {}}});
        assert_eq!(decode_assistant_usage(&other), AssistantUsage::OtherRow);

        let partial = json!({"type": "assistant", "message": {"id": 7, "usage": {}}});
        assert_eq!(
            decode_assistant_usage(&partial),
            AssistantUsage::Observed(UsageObservation {
                message_id: None,
                model: None,
                input: None,
                output: None,
                cache_read: None,
                cache_write: None,
            }),
        );
    }

    #[test]
    fn assistant_rate_limit_uses_only_the_outer_error_and_raw_timestamp() {
        let is_limit = |text: &str| text.starts_with("limit: ");
        let long_reason = format!("limit: {}", "x".repeat(500));
        let row = json!({"type": "assistant", "error": long_reason, "timestamp": null});
        assert_eq!(
            decode_rate_limit(&row, is_limit),
            RateLimitObservation::Reported {
                reason: &long_reason,
                timestamp: Some(&Value::Null),
            }
        );
        let nested_error = json!({"type": "assistant", "message": {"error": "limit: nested"}});
        let null_error = json!({"type": "assistant", "error": null});
        for cleared in [nested_error, null_error] {
            assert_eq!(
                decode_rate_limit(&cleared, is_limit),
                RateLimitObservation::Cleared
            );
        }
        for ignored in [
            json!({"type": "assistant", "error": ["limit: array"]}),
            json!({"type": "assistant", "error": "unrelated"}),
            json!({"type": "Assistant", "error": "limit: mixed case"}),
            json!({"type": "user", "error": "limit: user"}),
        ] {
            assert_eq!(
                decode_rate_limit(&ignored, is_limit),
                RateLimitObservation::Unchanged
            );
        }
    }

    #[test]
    fn nested_rate_limit_respects_excluded_keys_depth_and_array_order() {
        let is_limit = |text: &str| text.starts_with("limit: ");
        let row = json!({
            "type": "api-request",
            "message": [
                {"uuid": "limit: uuid", "sessionId": "limit: sessionId",
                 "parentUuid": "limit: parentUuid", "cwd": "limit: cwd",
                 "timestamp": "limit: timestamp", "requestDigest": "limit: requestDigest",
                 "shapeHash": "limit: shapeHash", "id": {"body": "limit: id"}},
                {"nested": {"deeper": {"body": "limit: too deep"}}},
                {"nested": {"body": "limit: first"}},
                "limit: later",
            ],
            "timestamp": 42,
        });
        assert_eq!(
            decode_rate_limit(&row, is_limit),
            RateLimitObservation::Reported {
                reason: "limit: first",
                timestamp: Some(&json!(42)),
            }
        );
        let ninth = json!({"type": "system", "message": [
            null, null, null, null, null, null, null, null, "limit: ninth",
        ]});
        assert_eq!(
            decode_rate_limit(&ninth, is_limit),
            RateLimitObservation::Unchanged
        );
    }

    #[test]
    fn nested_rate_limit_measures_the_inclusive_length_bound_in_bytes() {
        let is_limit = |text: &str| text.starts_with("limit");
        let bound = format!("limit {}", "é".repeat(247));
        assert_eq!(bound.len(), 500);
        let too_long = format!("{bound}x");
        let row = json!({"type": "system", "message": [too_long, bound]});
        assert_eq!(
            decode_rate_limit(&row, is_limit),
            RateLimitObservation::Reported {
                reason: &bound,
                timestamp: None,
            }
        );
    }
}
