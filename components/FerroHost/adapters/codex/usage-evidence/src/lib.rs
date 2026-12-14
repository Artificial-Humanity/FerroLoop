//! Observes native Codex usage and account plan evidence.

use serde_json::Value;

mod account;
mod quota;
mod snapshot;

pub use account::{read_account_plan, rollout_matches_account_home};
pub use quota::{
    QuotaRecord, QuotaWindowEvidence, RolloutQuota, account_plan_from_auth, latest_rollout_quota,
    normalize_codex_plan, quota_records,
};
pub use snapshot::{SnapshotCursor, SnapshotReconciliation};

/// Native context measurements from the same Codex token-count record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextUsageEvidence {
    pub used_tokens: u64,
    pub reported_max: Option<u64>,
}

/// Read the latest rollout token count with positive usage, preferring the
/// last-turn counter to the total counter in that record.
pub fn latest_context_usage(raw: &str) -> Option<ContextUsageEvidence> {
    raw.lines().rev().find_map(|line| {
        let trimmed = line.trim();
        if !trimmed.contains("\"token_count\"") {
            return None;
        }
        let row = serde_json::from_str::<Value>(trimmed).ok()?;
        if row.get("type").and_then(Value::as_str) != Some("event_msg") {
            return None;
        }
        let payload = token_count_payload(&row)?;
        let positive = |pointer| payload.pointer(pointer)?.as_u64().filter(|&n| n > 0);
        let used_tokens = positive("/info/last_token_usage/total_tokens")
            .or_else(|| positive("/info/total_token_usage/total_tokens"))?;
        Some(ContextUsageEvidence {
            used_tokens,
            reported_max: positive("/info/model_context_window"),
        })
    })
}

/// Counters reported in a Codex usage object. Missing or invalid numbers remain absent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsageCounters {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
}

/// Native facts carried by one already-decoded transcript row.
#[derive(Debug, PartialEq, Eq)]
pub enum UsageEvidence<'a> {
    Other,
    SessionMeta {
        parent_thread_id: Option<&'a str>,
        timestamp: Option<&'a Value>,
        history_start_ordinal: Option<u64>,
    },
    TurnContext {
        model: Option<&'a str>,
    },
    TokenCount {
        ordinal: Option<u64>,
        total: Option<UsageCounters>,
        last: Option<UsageCounters>,
    },
}

/// Read Codex's native event fields from an already-decoded transcript row.
pub fn decode_usage(row: &Value) -> UsageEvidence<'_> {
    match row.get("type").and_then(Value::as_str) {
        Some("session_meta") => UsageEvidence::SessionMeta {
            parent_thread_id: row
                .pointer("/payload/parent_thread_id")
                .and_then(Value::as_str),
            timestamp: row.pointer("/payload/timestamp"),
            history_start_ordinal: row
                .pointer("/payload/subagent_history_start_ordinal")
                .and_then(Value::as_u64),
        },
        Some("turn_context") => UsageEvidence::TurnContext {
            model: row.pointer("/payload/model").and_then(Value::as_str),
        },
        Some("event_msg") => {
            let Some(payload) = token_count_payload(row) else {
                return UsageEvidence::Other;
            };
            UsageEvidence::TokenCount {
                ordinal: row.get("ordinal").and_then(Value::as_u64),
                total: payload
                    .pointer("/info/total_token_usage")
                    .and_then(counters),
                last: payload.pointer("/info/last_token_usage").and_then(counters),
            }
        }
        _ => UsageEvidence::Other,
    }
}

fn token_count_payload(row: &Value) -> Option<&Value> {
    let payload = row.get("payload")?;
    (payload.get("type").and_then(Value::as_str) == Some("token_count")).then_some(payload)
}

fn counters(value: &Value) -> Option<UsageCounters> {
    let object = value.as_object()?;
    let get = |key| object.get(key).and_then(Value::as_u64);
    Some(UsageCounters {
        input: get("input_tokens"),
        output: get("output_tokens"),
        cache_read: get("cached_input_tokens"),
        cache_write: get("cache_write_input_tokens"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn latest_context_usage_requires_current_positive_integer_evidence() {
        let raw = r#"
            {"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"total_tokens":2},"model_context_window":20}}}
            {"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"total_tokens":0},"total_token_usage":{"total_tokens":3},"model_context_window":"30"}}}
            {"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"total_tokens":4.0},"total_token_usage":{"total_tokens":-4},"model_context_window":40}}}
            {"type":"event_msg","payload":{"type":"token_\u0063ount","info":{"last_token_usage":{"total_tokens":5}}}}
            {"type":"other","payload":{"type":"token_count","info":{"last_token_usage":{"total_tokens":6}}}}
            {"type":"event_msg","decoy":"token_count","payload":{"type":"other","info":{"last_token_usage":{"total_tokens":7}}}}
            { broken "token_count"
        "#;
        assert_eq!(
            latest_context_usage(raw),
            Some(ContextUsageEvidence {
                used_tokens: 3,
                reported_max: None,
            })
        );

        let escaping_with_decoy = r#"{"type":"event_msg","decoy":"token_count","payload":{"type":"token_\u0063ount","info":{"last_token_usage":{"total_tokens":8},"total_token_usage":{"total_tokens":80},"model_context_window":90}}}"#;
        assert_eq!(
            latest_context_usage(escaping_with_decoy),
            Some(ContextUsageEvidence {
                used_tokens: 8,
                reported_max: Some(90),
            })
        );
        assert_eq!(
            latest_context_usage(
                r#"{"type":"event_msg","payload":{"type":"token_count","info":{"model_context_window":10}}}"#
            ),
            None
        );
    }

    #[test]
    fn metadata_and_context_keep_provider_fields_raw() {
        let meta = json!({
            "type": "session_meta",
            "timestamp": 123,
            "ordinal": 7,
            "payload": {
                "parent_thread_id": "unvalidated parent",
                "timestamp": [1, 2],
                "subagent_history_start_ordinal": 0
            }
        });
        assert_eq!(
            decode_usage(&meta),
            UsageEvidence::SessionMeta {
                parent_thread_id: Some("unvalidated parent"),
                timestamp: Some(&json!([1, 2])),
                history_start_ordinal: Some(0),
            }
        );
        let context = json!({"type": "turn_context", "payload": {"model": " raw model "}});
        assert_eq!(
            decode_usage(&context),
            UsageEvidence::TurnContext {
                model: Some(" raw model "),
            }
        );
        let invalid = json!({"type": "turn_context", "payload": {"model": 5}});
        assert_eq!(
            decode_usage(&invalid),
            UsageEvidence::TurnContext { model: None }
        );
    }

    #[test]
    fn counters_preserve_zero_missing_and_object_shape() {
        let row = |total: Value, last: Value| {
            json!({
                "type": "event_msg",
                "ordinal": 0,
                "payload": {"type": "token_count", "info": {
                    "total_token_usage": total, "last_token_usage": last
                }}
            })
        };
        let partial = row(
            json!({"input_tokens": 0, "output_tokens": "3", "cached_input_tokens": 7,
                "cache_write_input_tokens": -1}),
            json!({"input_tokens": 2, "output_tokens": 4, "cache_write_input_tokens": 0}),
        );
        assert_eq!(
            decode_usage(&partial),
            UsageEvidence::TokenCount {
                ordinal: Some(0),
                total: Some(UsageCounters {
                    input: Some(0),
                    output: None,
                    cache_read: Some(7),
                    cache_write: None,
                }),
                last: Some(UsageCounters {
                    input: Some(2),
                    output: Some(4),
                    cache_read: None,
                    cache_write: Some(0),
                }),
            }
        );
        assert_eq!(
            decode_usage(&row(json!({}), json!([]))),
            UsageEvidence::TokenCount {
                ordinal: Some(0),
                total: Some(UsageCounters::default()),
                last: None,
            }
        );
        let missing =
            json!({"type": "event_msg", "ordinal": -1, "payload": {"type": "token_count"}});
        assert_eq!(
            decode_usage(&missing),
            UsageEvidence::TokenCount {
                ordinal: None,
                total: None,
                last: None,
            }
        );
    }

    #[test]
    fn token_count_requires_both_event_discriminators() {
        for other in [
            json!(null),
            json!({"type": "token_count"}),
            json!({"type": "event_msg", "payload": "token_count"}),
            json!({"type": "event_msg", "payload": {"type": "other"}}),
        ] {
            assert_eq!(decode_usage(&other), UsageEvidence::Other);
        }
    }
}
