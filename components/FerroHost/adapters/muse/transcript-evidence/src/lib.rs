//! Native user intent, display, model, token, and quota evidence from Muse transcript rows.

use serde_json::Value;

const RUNTIME_SESSION_TYPE: &str = "runtime.session";
const ACCEPTED_USER_INTENT_TYPE: &str = "runtime.user_intent.accepted";

/// Recognize a parsed accepted-user-intent event even when its payload is absent.
pub fn is_accepted_user_intent(row: &Value) -> bool {
    row.get("payload_type").and_then(Value::as_str) == Some(ACCEPTED_USER_INTENT_TYPE)
}

/// Project user-side model messages in source order using the caller's identity text rules.
/// The envelope can carry identity evidence with any event kind. Callers can narrow the
/// eligible events before projecting the messages.
pub fn identity_model_messages_text(
    row: &Value,
    mut project_content: impl FnMut(&Value) -> Option<String>,
) -> Option<String> {
    let parts: Vec<String> = row
        .pointer("/payload/model_messages")?
        .as_array()?
        .iter()
        .filter(|message| {
            message
                .get("role")
                .and_then(Value::as_str)
                .is_none_or(|role| role.eq_ignore_ascii_case("user"))
        })
        .filter_map(|message| message.get("content").and_then(&mut project_content))
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// Extract the nonempty text forms from a Muse accepted user intent JSONL row.
/// This is the delivery evidence view, with exact user roles and text block tags.
pub fn accepted_user_intent_texts(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    // Keep the delivery scan's literal prefilter before decoding the event.
    if !trimmed.contains(ACCEPTED_USER_INTENT_TYPE) {
        return Vec::new();
    }
    let Ok(row) = serde_json::from_str::<Value>(trimmed) else {
        return Vec::new();
    };
    if !is_accepted_user_intent(&row) {
        return Vec::new();
    }
    let Some(payload) = row.get("payload") else {
        return Vec::new();
    };
    let mut texts = Vec::new();
    if let Some(text) = payload.get("text").and_then(Value::as_str)
        && !text.is_empty()
    {
        texts.push(text.to_string());
    }
    if let Some(messages) = payload.get("model_messages").and_then(Value::as_array) {
        let mut message_parts = Vec::new();
        for message in messages {
            let role_ok = message
                .get("role")
                .and_then(Value::as_str)
                .is_none_or(|r| r == "user");
            if !role_ok {
                continue;
            }
            match message.get("content") {
                Some(Value::String(text)) if !text.is_empty() => {
                    message_parts.push(text.to_string());
                }
                Some(Value::Array(blocks)) => {
                    let mut block_parts = Vec::new();
                    for block in blocks {
                        let kind_ok = block
                            .get("kind")
                            .and_then(Value::as_str)
                            .is_none_or(|k| k == "text");
                        let type_ok = block
                            .get("type")
                            .and_then(Value::as_str)
                            .is_none_or(|t| t == "text");
                        if kind_ok
                            && type_ok
                            && let Some(t) = block.get("text").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            block_parts.push(t);
                        }
                    }
                    if !block_parts.is_empty() {
                        message_parts.push(block_parts.join("\n"));
                    }
                }
                _ => {}
            }
        }
        if !message_parts.is_empty() {
            let joined = message_parts.join("\n");
            if !texts.contains(&joined) {
                texts.push(joined);
            }
        }
    }
    texts
}

/// Display fields from one parsed Muse transcript row.
#[derive(Debug, PartialEq, Eq)]
pub enum DisplayEvent<'a> {
    UserIntent(Vec<&'a Value>),
    PeerMessage(&'a str),
    AssistantMessage(&'a str),
    Reasoning(&'a str),
    ToolCalls(&'a [Value]),
    ToolResults(Vec<&'a str>),
    RunFailed {
        status: &'a str,
        reason: Option<&'a str>,
    },
    RunCompleted,
}

/// Decode the exact native row types used in transcript display.
pub fn display_event(row: &Value) -> Option<DisplayEvent<'_>> {
    match row.get("payload_type").and_then(Value::as_str)? {
        ACCEPTED_USER_INTENT_TYPE => {
            let messages = row.pointer("/payload/model_messages")?.as_array()?;
            let contents = messages.iter().filter_map(|message| message.get("content"));
            Some(DisplayEvent::UserIntent(contents.collect()))
        }
        "peer_message.admission.requested" => {
            trimmed_text(row.pointer("/payload/body")).map(DisplayEvent::PeerMessage)
        }
        RUNTIME_SESSION_TYPE if row.pointer("/payload/kind")?.as_str()? == "run" => {
            let event = row.pointer("/payload/event")?;
            match event.get("kind").and_then(Value::as_str)? {
                "assistant_message_committed" => trimmed_text(event.get("text"))
                    .filter(|text| *text != "[Previous turn ended without an assistant reply.]")
                    .map(DisplayEvent::AssistantMessage),
                "reasoning_summary_committed" => {
                    trimmed_text(event.get("text")).map(DisplayEvent::Reasoning)
                }
                "assistant_tool_calls_committed" => {
                    let calls = event.get("tool_calls")?.as_array()?;
                    Some(DisplayEvent::ToolCalls(calls))
                }
                "tool_result_batch_committed" => {
                    let results = event.get("results")?.as_array()?;
                    let texts: Vec<_> = results
                        .iter()
                        .filter_map(|item| item.get("text").and_then(Value::as_str))
                        .filter(|text| !text.trim().is_empty())
                        .collect();
                    (!texts.is_empty()).then_some(DisplayEvent::ToolResults(texts))
                }
                "terminal" => match event.get("terminal").and_then(Value::as_str)? {
                    "completed" => Some(DisplayEvent::RunCompleted),
                    status => {
                        let status = status.trim();
                        matches!(status, "failed" | "cancelled" | "aborted").then(|| {
                            DisplayEvent::RunFailed {
                                status,
                                reason: trimmed_text(event.get("reason")),
                            }
                        })
                    }
                },
                _ => None,
            }
        }
        _ => None,
    }
}

fn trimmed_text(value: Option<&Value>) -> Option<&str> {
    let text = value?.as_str()?.trim();
    (!text.is_empty()).then_some(text)
}

/// Transcript events that set or clear the current quota exhaustion observation.
#[derive(Debug, PartialEq, Eq)]
pub enum QuotaEvent {
    ModelCompleted,
    Exhausted {
        reason: String,
        observed_at: Option<Value>,
    },
}

/// Decode quota events in file order, preserving the timestamp field as supplied.
pub fn quota_events(transcript: &str) -> impl Iterator<Item = QuotaEvent> + '_ {
    transcript.lines().filter_map(|line| {
        let line = line.trim();
        if !line.contains(RUNTIME_SESSION_TYPE) {
            return None;
        }
        let mut row: Value = serde_json::from_str(line).ok()?;
        if row.get("payload_type").and_then(Value::as_str) != Some(RUNTIME_SESSION_TYPE) {
            return None;
        }
        let event = row.pointer_mut("/payload/event")?.as_object_mut()?;
        match event.get("kind").and_then(Value::as_str)? {
            "model_completed" => Some(QuotaEvent::ModelCompleted),
            "model_failure_terminal_intent" | "failed" => {
                let Value::String(reason) = event.remove("reason")? else {
                    return None;
                };
                if !reason.contains("Subscription quota exhausted") {
                    return None;
                }
                let row = row.as_object_mut()?;
                let observed_at = row
                    .remove("recorded_at")
                    .or_else(|| row.remove("timestamp"));
                Some(QuotaEvent::Exhausted {
                    reason,
                    observed_at,
                })
            }
            _ => None,
        }
    })
}

/// The latest active subscription exhaustion reported by a Muse transcript.
#[derive(Debug, PartialEq, Eq)]
pub struct QuotaExhaustion {
    pub reason: String,
    pub resets_at_ms: Option<u64>,
    pub observed_at_ms: Option<u64>,
}

/// Track exhaustion in file order. Completion clears it, and only the latest
/// remaining failure is checked for expiry against the caller's clock.
pub fn latest_quota_exhaustion(
    transcript: &str,
    now_ms: u64,
    mut parse_observed_timestamp: impl FnMut(&Value) -> Option<u64>,
    mut parse_reset_timestamp: impl FnMut(&str) -> Option<u64>,
) -> Option<QuotaExhaustion> {
    let mut exhaustion = None;
    for event in quota_events(transcript) {
        exhaustion = match event {
            QuotaEvent::ModelCompleted => None,
            QuotaEvent::Exhausted {
                reason,
                observed_at,
            } => Some(QuotaExhaustion {
                resets_at_ms: reset_token_from_reason(&reason).and_then(&mut parse_reset_timestamp),
                reason,
                observed_at_ms: observed_at.as_ref().and_then(&mut parse_observed_timestamp),
            }),
        };
    }
    exhaustion.filter(|current| current.resets_at_ms.is_none_or(|reset| reset > now_ms))
}

/// Extract the first reset token from an exhaustion reason for the caller to parse.
pub fn reset_token_from_reason(reason: &str) -> Option<&str> {
    reason.split_once("resets at ")?.1.split_whitespace().next()
}

/// Return the most recent nonblank model ID in a session metadata row.
pub fn latest_model_id(transcript: &str) -> Option<String> {
    const METADATA_TYPE: &str = "runtime.session.metadata";
    transcript
        .lines()
        .rev()
        .filter(|line| line.contains(METADATA_TYPE))
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter(|row| row.get("payload_type").and_then(Value::as_str) == Some(METADATA_TYPE))
        .find_map(|row| {
            row.pointer("/payload/record/model_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .map(str::to_owned)
        })
}

/// The context tokens and optional model reported by a completed call.
#[derive(Debug, PartialEq, Eq)]
pub struct CompletedContextUsage {
    pub used_tokens: u64,
    pub reported_model: Option<String>,
}

/// Decode the newest completion with positive context usage from caller-supplied text.
///
/// Measured input plus output wins over the prompt estimate from the same event. The
/// consumer can supply a model from session metadata when the completion omits it.
pub fn latest_completed_context_usage(transcript: &str) -> Option<CompletedContextUsage> {
    transcript
        .lines()
        .rev()
        .map(str::trim)
        .filter(|line| line.contains("\"model_completed\""))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|row| {
            let event = completed_model_event(&row)?;
            let counter = |field| event.pointer(field).and_then(Value::as_u64).unwrap_or(0);
            let measured =
                counter("/usage/input_tokens").saturating_add(counter("/usage/output_tokens"));
            let used_tokens = if measured > 0 {
                measured
            } else {
                counter("/estimated_prompt_tokens")
            };
            if used_tokens == 0 {
                return None;
            }
            Some(CompletedContextUsage {
                used_tokens,
                reported_model: event
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                    .map(str::to_owned),
            })
        })
}

fn completed_model_event(row: &Value) -> Option<&Value> {
    let event = row.pointer("/payload/event")?;
    (event.get("kind").and_then(Value::as_str) == Some("model_completed")).then_some(event)
}

/// Evidence classification for an already parsed transcript row.
#[derive(Debug, PartialEq, Eq)]
pub enum CompletedUsage<'a> {
    OtherRow,
    MissingUsage,
    Observed(UsageObservation<'a>),
}

/// Token counts and the raw model label from a completed model call.
#[derive(Debug, PartialEq, Eq)]
pub struct UsageObservation<'a> {
    pub model: Option<&'a str>,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
}

/// Read the optional unsigned counters reported by a `model_completed` event.
pub fn decode_completed_usage(row: &Value) -> CompletedUsage<'_> {
    let Some(event) = completed_model_event(row) else {
        return CompletedUsage::OtherRow;
    };
    let Some(usage) = event.get("usage").filter(|usage| usage.is_object()) else {
        return CompletedUsage::MissingUsage;
    };
    let counter = |key| usage.get(key).and_then(Value::as_u64);
    CompletedUsage::Observed(UsageObservation {
        model: event.get("model").and_then(Value::as_str),
        input: counter("input_tokens"),
        output: counter("output_tokens"),
        cache_read: counter("cache_read_tokens"),
        cache_write: counter("cache_write_tokens"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn identity_model_messages_project_only_user_side_content_in_order() {
        let row = json!({"payload_type": "another.event", "payload": {"model_messages": [
            {"role": "assistant", "content": "excluded"},
            {"role": "USER", "content": "first"},
            {"content": null},
            {"role": 7, "content": ""},
            {"role": "user"},
            {"role": "user", "content": "last"}
        ]}});
        let mut projected = Vec::new();
        let text = identity_model_messages_text(&row, |content| {
            projected.push(content.clone());
            content.as_str().map(str::to_owned)
        });
        assert_eq!(
            projected,
            [json!("first"), Value::Null, json!(""), json!("last")]
        );
        assert_eq!(text.as_deref(), Some("first\n\nlast"));
        assert_eq!(identity_model_messages_text(&row, |_| None), None);
    }

    #[test]
    fn display_intent_keeps_content_from_all_roles_in_order() {
        let row = serde_json::json!({
            "payload_type": "runtime.user_intent.accepted",
            "payload": {
                "text": "delivery text only",
                "model_messages": [
                    {"role": "assistant", "content": "assistant text"},
                    {"role": "USER", "content": [{"text": "block"}]},
                    {"role": "user", "content": ""},
                    {"role": "user", "content": null},
                    {"role": "user"}
                ]
            }
        });
        let contents =
            [0, 1, 2, 3].map(|index| &row["payload"]["model_messages"][index]["content"]);
        assert_eq!(
            display_event(&row),
            Some(DisplayEvent::UserIntent(contents.to_vec()))
        );
        assert_eq!(
            display_event(&serde_json::json!({"payload_type": "runtime.user_intent.accepted"})),
            None
        );
    }

    #[test]
    fn display_requires_run_rows_and_uses_exact_completion_status() {
        let row = |kind, event| json!({"payload_type": "runtime.session", "payload": {"kind": kind, "event": event}});
        let completed = json!({"kind": "terminal", "terminal": "completed"});
        assert_eq!(display_event(&row("summary", &completed)), None);
        assert_eq!(
            display_event(&row("run", &completed)),
            Some(DisplayEvent::RunCompleted)
        );
        let padded = json!({"kind": "terminal", "terminal": " completed "});
        assert_eq!(display_event(&row("run", &padded)), None);
        let failed = json!({"kind": "terminal", "terminal": " failed ", "reason": " cause "});
        assert_eq!(
            display_event(&row("run", &failed)),
            Some(DisplayEvent::RunFailed {
                status: "failed",
                reason: Some("cause"),
            })
        );
    }

    #[test]
    fn display_rejects_the_native_placeholder_and_preserves_nonblank_tool_result_text() {
        let row = |event| json!({"payload_type": "runtime.session", "payload": {"kind": "run", "event": event}});
        assert_eq!(
            display_event(&row(json!({
                "kind": "assistant_message_committed",
                "text": " [Previous turn ended without an assistant reply.] ",
            }))),
            None
        );
        assert_eq!(
            display_event(&row(json!({
                "kind": "tool_result_batch_committed",
                "results": [{"text": " first "}, {"text": " "}, {"text": 7}, {"text": "second\n"}],
            }))),
            Some(DisplayEvent::ToolResults(vec![" first ", "second\n"]))
        );
    }

    #[test]
    fn quota_source_prefilter_and_timestamp_presence_are_independent_of_display() {
        let transcript = r#"
{ malformed runtime.session
{"payload_type":"different","payload":{"event":{"kind":"failed","reason":"runtime.session Subscription quota exhausted"}}}
{"payload_type":"runtime.\u0073ession","payload":{"event":{"kind":"failed","reason":"Subscription quota exhausted"}}}
{"payload_type":"runtime.session","payload":{"event":{"kind":"failed","reason":"subscription quota exhausted"}}}
{"payload_type":"runtime.session","payload":{"kind":"summary","event":{"kind":"failed","reason":" Subscription quota exhausted "}},"recorded_at":null,"timestamp":71}
{"payload_type":"runtime.session","payload":{"event":{"kind":"model_completed"}}}
{"payload_type":"runtime.session","payload":{"event":{"kind":"model_failure_terminal_intent","reason":"Subscription quota exhausted"}},"timestamp":72}
"#;
        assert_eq!(
            quota_events(transcript).collect::<Vec<_>>(),
            [
                QuotaEvent::Exhausted {
                    reason: " Subscription quota exhausted ".to_string(),
                    observed_at: Some(Value::Null),
                },
                QuotaEvent::ModelCompleted,
                QuotaEvent::Exhausted {
                    reason: "Subscription quota exhausted".to_string(),
                    observed_at: Some(json!(72)),
                }
            ]
        );
        assert_eq!(
            reset_token_from_reason("quota resets at \t2099-01-01T00:00:00Z. later resets at 42"),
            Some("2099-01-01T00:00:00Z.")
        );
        assert_eq!(reset_token_from_reason("quota resets at   "), None);
    }

    #[test]
    fn quota_timeline_replaces_exhaustion_before_applying_expiry() {
        let row = |event| json!({"payload_type": "runtime.session", "payload": {"event": event}});
        let failure = |kind, reason| row(json!({"kind": kind, "reason": reason}));
        let mut first = failure("failed", "Subscription quota exhausted, resets at 50");
        first["recorded_at"] = json!(90);
        let latest_reason = " Subscription quota exhausted, resets at 30 ";
        let mut latest = failure("model_failure_terminal_intent", latest_reason);
        latest["timestamp"] = json!("70");
        let transcript = format!("{first}\n{latest}\n");
        let current = |raw: &str, now_ms| {
            latest_quota_exhaustion(
                raw,
                now_ms,
                |value| value.as_u64().or_else(|| value.as_str()?.parse().ok()),
                |token| token.parse().ok(),
            )
        };
        assert_eq!(
            current(&transcript, 29),
            Some(QuotaExhaustion {
                reason: latest_reason.to_string(),
                resets_at_ms: Some(30),
                observed_at_ms: Some(70),
            }),
        );
        assert_eq!(current(&transcript, 30), None);
        assert_eq!(current(&transcript, 31), None);

        let unknown_reason = "Subscription quota exhausted, resets at invalid";
        let mut unknown = failure("failed", unknown_reason);
        unknown["recorded_at"] = Value::Null;
        unknown["timestamp"] = json!(60);
        let completed = row(json!({"kind": "model_completed"}));
        let replaced = format!("{transcript}{unknown}\n");
        let cleared = format!("{replaced}{completed}\n");
        let resumed = format!("{cleared}{unknown}");
        let exhaustion_without_times = Some(QuotaExhaustion {
            reason: unknown_reason.to_string(),
            resets_at_ms: None,
            observed_at_ms: None,
        });
        assert_eq!(current(&replaced, 29), exhaustion_without_times);
        assert_eq!(current(&cleared, 29), None);
        assert_eq!(current(&resumed, 29), exhaustion_without_times);
    }

    #[test]
    fn completed_usage_keeps_native_label_and_optional_unsigned_counters() {
        let row = serde_json::json!({"payload": {"event": {
            "kind": "model_completed",
            "model": " native label ",
            "usage": {"input_tokens": 0, "output_tokens": 1.5, "cache_read_tokens": 3},
        }}});
        assert_eq!(
            decode_completed_usage(&row),
            CompletedUsage::Observed(UsageObservation {
                model: Some(" native label "),
                input: Some(0),
                output: None,
                cache_read: Some(3),
                cache_write: None,
            }),
        );
        for (kind, expected) in [
            ("MODEL_COMPLETED", CompletedUsage::OtherRow),
            ("model_completed", CompletedUsage::MissingUsage),
        ] {
            let row = serde_json::json!({"payload": {"event": {"kind": kind, "usage": null}}});
            assert_eq!(decode_completed_usage(&row), expected);
        }
    }
}
