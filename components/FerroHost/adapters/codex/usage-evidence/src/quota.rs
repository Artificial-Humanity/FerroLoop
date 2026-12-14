use base64::Engine as _;
use serde_json::Value;

use super::token_count_payload;

/// A window from Codex rate-limit evidence.
#[derive(Debug, PartialEq)]
pub struct QuotaWindowEvidence {
    pub used_percent: f64,
    pub window_minutes: Option<u64>,
    pub resets_at_ms: Option<u64>,
}

/// A rate-limits object and its unparsed rollout timestamp.
#[derive(Debug, PartialEq)]
pub struct QuotaRecord {
    pub timestamp: Option<Value>,
    pub tier: Option<String>,
    pub exhausted_reason: Option<String>,
    pub primary: Option<QuotaWindowEvidence>,
    pub secondary: Option<QuotaWindowEvidence>,
}

/// Read matching rate-limit events in rollout order from the supplied JSONL.
pub fn quota_records(raw: &str) -> impl Iterator<Item = QuotaRecord> + '_ {
    raw.lines().filter_map(|line| {
        let trimmed = line.trim();
        if !trimmed.contains("\"token_count\"") || !trimmed.contains("rate_limits") {
            return None;
        }
        let mut row = serde_json::from_str::<Value>(trimmed).ok()?;
        if row.get("type").and_then(Value::as_str) != Some("event_msg") {
            return None;
        }
        let limits = token_count_payload(&row)?.get("rate_limits")?.as_object()?;
        let nonempty = |key| {
            limits
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let tier = nonempty("plan_type").map(normalize_codex_plan);
        let exhausted_reason = nonempty("rate_limit_reached_type").map(str::to_owned);
        let primary = limits.get("primary").and_then(window);
        let secondary = limits.get("secondary").and_then(window);
        Some(QuotaRecord {
            timestamp: row.get_mut("timestamp").map(Value::take),
            tier,
            exhausted_reason,
            primary,
            secondary,
        })
    })
}

fn window(value: &Value) -> Option<QuotaWindowEvidence> {
    let used = value.get("used_percent")?;
    let used_percent = used
        .as_f64()
        .or_else(|| used.as_i64().map(|n| n as f64))
        .or_else(|| used.as_u64().map(|n| n as f64))?;
    let window_minutes = value
        .get("window_minutes")
        .and_then(Value::as_u64)
        .filter(|minutes| *minutes > 0);
    let resets_at_ms = value.get("resets_at").and_then(|raw| {
        raw.as_i64()
            .or_else(|| raw.as_u64().map(|n| n as i64))
            .or_else(|| raw.as_f64().map(|n| n as i64))
            .filter(|secs| *secs > 0)
            .map(|secs| (secs as u64).saturating_mul(1000))
    });
    Some(QuotaWindowEvidence {
        used_percent,
        window_minutes,
        resets_at_ms,
    })
}

/// The latest usable Codex rollout quota after applying native window defaults and resets.
#[derive(Debug, PartialEq)]
pub struct RolloutQuota {
    pub tier: Option<String>,
    pub primary: Option<QuotaWindowEvidence>,
    pub secondary: Option<QuotaWindowEvidence>,
    pub exhausted_reason: Option<String>,
    pub observed_at_ms: Option<u64>,
}

/// Interpret each rate-limit record in rollout order and retain the last usable one.
/// The caller supplies the observation time and its parser for native row timestamps.
pub fn latest_rollout_quota(
    raw: &str,
    now_ms: u64,
    mut timestamp_ms: impl FnMut(&Value) -> Option<u64>,
) -> Option<RolloutQuota> {
    let with_default_minutes = |mut window: QuotaWindowEvidence, minutes| {
        window.window_minutes.get_or_insert(minutes);
        window
    };
    let expired =
        |window: &QuotaWindowEvidence| window.resets_at_ms.is_some_and(|reset| reset <= now_ms);
    let mut latest = None;
    for record in quota_records(raw) {
        let observed_at_ms = record.timestamp.as_ref().and_then(&mut timestamp_ms);
        let tier = record.tier;
        let mut exhausted_reason = record.exhausted_reason;
        let mut primary = record.primary.map(|w| with_default_minutes(w, 300));
        let mut secondary = record.secondary.map(|w| with_default_minutes(w, 10_080));
        if secondary.is_none()
            && primary
                .as_ref()
                .and_then(|w| w.window_minutes)
                .is_some_and(|minutes| minutes >= 1440)
        {
            secondary = primary.take();
        }
        let any_expired =
            primary.as_ref().is_some_and(expired) || secondary.as_ref().is_some_and(expired);
        let primary = primary.filter(|w| !expired(w));
        let secondary = secondary.filter(|w| !expired(w));
        if any_expired
            && !primary
                .iter()
                .chain(&secondary)
                .any(|w| w.used_percent >= 100.0)
        {
            exhausted_reason = None;
        }
        if tier.is_none() && exhausted_reason.is_none() && primary.is_none() && secondary.is_none()
        {
            continue;
        }
        latest = Some(RolloutQuota {
            tier,
            primary,
            secondary,
            exhausted_reason,
            observed_at_ms,
        });
    }
    latest
}

/// Extract the display plan from a Codex auth document's unverified token payload.
pub fn account_plan_from_auth(bytes: &[u8]) -> Option<String> {
    let auth: Value = serde_json::from_slice(bytes).ok()?;
    let token = auth.pointer("/tokens/id_token")?.as_str()?;
    let mut segments = token.split('.');
    let _header = segments.next()?;
    let payload = segments.next()?;
    let _signature = segments.next()?;
    if segments.next().is_some() || payload.is_empty() {
        return None;
    }
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .ok()?;
    let claims: Value = serde_json::from_slice(&payload).ok()?;
    let plan = claims
        .get("https://api.openai.com/auth")?
        .get("chatgpt_plan_type")?
        .as_str()?
        .trim();
    if plan.is_empty()
        || plan.len() > 64
        || !plan
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    Some(normalize_codex_plan(plan))
}

/// Normalize Codex's legacy plan spelling for display.
pub fn normalize_codex_plan(plan: &str) -> String {
    let key = plan.trim().to_ascii_lowercase();
    if matches!(key.as_str(), "prolite" | "pro_lite" | "pro-lite") {
        "pro".to_owned()
    } else {
        plan.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rollout_row(limits: Value, timestamp: Value) -> String {
        json!({
            "type": "event_msg",
            "timestamp": timestamp,
            "payload": {"type": "token_count", "rate_limits": limits}
        })
        .to_string()
    }

    #[test]
    fn latest_quota_partitions_windows_before_expiring_them() {
        let cases = [
            (
                "short primary stays primary",
                json!({"primary": {"used_percent": 41, "window_minutes": 1439}}),
                Some((41.0, Some(1439), None)),
                None,
                None,
            ),
            (
                "daily primary moves to the empty secondary",
                json!({"primary": {"used_percent": 41, "window_minutes": 1440}}),
                None,
                Some((41.0, Some(1440), None)),
                None,
            ),
            (
                "even an expired secondary prevents repartition",
                json!({
                    "primary": {"used_percent": 41, "window_minutes": 1440},
                    "secondary": {"used_percent": 100, "resets_at": 2},
                    "rate_limit_reached_type": "secondary"
                }),
                Some((41.0, Some(1440), None)),
                None,
                None,
            ),
            (
                "at reset, the expired primary no longer supports an exhaustion reason",
                json!({
                    "primary": {"used_percent": 100, "resets_at": 2},
                    "secondary": {"used_percent": 99.9, "resets_at": 3},
                    "rate_limit_reached_type": "primary"
                }),
                None,
                Some((99.9, Some(10_080), Some(3000))),
                None,
            ),
            (
                "a sibling at exactly 100 percent still supports the original exhaustion reason",
                json!({
                    "primary": {"used_percent": 100, "resets_at": 2},
                    "secondary": {"used_percent": 100},
                    "rate_limit_reached_type": "primary"
                }),
                None,
                Some((100.0, Some(10_080), None)),
                Some("primary"),
            ),
            (
                "windows without a reset stay live with defaults",
                json!({
                    "primary": {"used_percent": 44},
                    "secondary": {"used_percent": 55},
                    "rate_limit_reached_type": "secondary"
                }),
                Some((44.0, Some(300), None)),
                Some((55.0, Some(10_080), None)),
                Some("secondary"),
            ),
        ];
        let values = |w: QuotaWindowEvidence| (w.used_percent, w.window_minutes, w.resets_at_ms);
        for (name, limits, primary, secondary, reason) in cases {
            let raw = rollout_row(limits, json!(42));
            let quota = latest_rollout_quota(&raw, 2000, Value::as_u64).expect(name);
            assert_eq!(quota.primary.map(values), primary, "{name}");
            assert_eq!(quota.secondary.map(values), secondary, "{name}");
            assert_eq!(quota.exhausted_reason.as_deref(), reason, "{name}");
            assert_eq!(quota.observed_at_ms, Some(42), "{name}");
        }
    }

    #[test]
    fn latest_quota_interprets_timestamps_in_file_order_even_for_discarded_records() {
        let rows = [
            rollout_row(json!({"primary": {"used_percent": 33}}), json!(99)),
            r#"{"type":"other","timestamp":88,"payload":{"type":"token_count","rate_limits":{}}}"#
                .to_owned(),
            rollout_row(json!({"plan_type": "prolite"}), json!(21)),
            rollout_row(
                json!({
                    "primary": {"used_percent": 100, "resets_at": 2},
                    "rate_limit_reached_type": "primary"
                }),
                Value::Null,
            ),
            r#"{"type":"event_msg","payload":{"type":"token_count","rate_limits":{}}}"#.to_owned(),
        ];
        let mut timestamps = Vec::new();
        let quota = latest_rollout_quota(&rows.join("\n"), 2000, |timestamp| {
            timestamps.push(timestamp.clone());
            timestamp.as_u64()
        });
        assert_eq!(timestamps, [json!(99), json!(21), Value::Null]);
        assert_eq!(
            quota,
            Some(RolloutQuota {
                tier: Some("pro".into()),
                primary: None,
                secondary: None,
                exhausted_reason: None,
                observed_at_ms: Some(21),
            })
        );
    }

    #[test]
    fn quota_records_require_literal_prefilters_and_exact_event_and_object_gates() {
        let raw = r#"
{ broken "token_count" rate_limits
{"type":"event_msg","payload":{"type":"token_\u0063ount","rate_limits":{"plan_type":"ignored"}}}
{"type":"event_msg","payload":{"type":"token_count","rate_\u006cimits":{"plan_type":"ignored"}}}
{"type":"other","payload":{"type":"token_count","rate_limits":{"plan_type":"ignored"}}}
{"type":"event_msg","token_count":true,"payload":{"type":"other","rate_limits":{"plan_type":"ignored"}}}
{"type":"event_msg","payload":{"type":"token_count","rate_limits":[]}}
{"type":"event_msg","payload":{"type":"token_count","rate_limits":null}}
      {"type":"event_msg","payload":{"type":"token_count","rate_limits":{}}}
{"type":"event_msg","decoy":"token_count","other":"rate_limits","timestamp":[4,"raw"],"payload":{"type":"token_\u0063ount","rate_\u006cimits":{"plan_type":" ","rate_limit_reached_type":"  "}}}
        "#;
        let mut records = quota_records(raw);
        assert_eq!(
            records.next(),
            Some(QuotaRecord {
                timestamp: None,
                tier: None,
                exhausted_reason: None,
                primary: None,
                secondary: None,
            }),
        );
        assert_eq!(
            records.next(),
            Some(QuotaRecord {
                timestamp: Some(json!([4, "raw"])),
                tier: Some(" ".to_owned()),
                exhausted_reason: Some("  ".to_owned()),
                primary: None,
                secondary: None,
            }),
        );
        assert!(records.next().is_none());
    }

    #[test]
    fn quota_windows_preserve_numeric_types_and_reset_cast_precedence() {
        let raw = r#"
{"type":"event_msg","timestamp":null,"payload":{"type":"token_count","rate_limits":{"plan_type":"","rate_limit_reached_type":false,"primary":{"used_percent":0,"window_minutes":0,"resets_at":9223372036854775808},"secondary":{"used_percent":-2.5,"window_minutes":7,"resets_at":12.9}}}}
{"type":"event_msg","payload":{"type":"token_count","rate_limits":{"plan_type":" PRO-LITE ","rate_limit_reached_type":"","primary":{"used_percent":"5","window_minutes":3,"resets_at":99},"secondary":{"used_percent":4,"window_minutes":5.0,"resets_at":1e30}}}}
        "#;
        let mut records = quota_records(raw);
        let record = records.next().unwrap();
        assert_eq!(record.timestamp, Some(Value::Null));
        assert_eq!(record.tier, None);
        assert_eq!(record.exhausted_reason, None);
        assert_eq!(
            record.primary,
            Some(QuotaWindowEvidence {
                used_percent: 0.0,
                window_minutes: None,
                resets_at_ms: None,
            }),
        );
        assert_eq!(
            record.secondary,
            Some(QuotaWindowEvidence {
                used_percent: -2.5,
                window_minutes: Some(7),
                resets_at_ms: Some(12_000),
            }),
        );
        let record = records.next().unwrap();
        assert_eq!(record.tier.as_deref(), Some("pro"));
        assert_eq!(record.exhausted_reason, None);
        assert_eq!(record.primary, None);
        assert_eq!(
            record.secondary,
            Some(QuotaWindowEvidence {
                used_percent: 4.0,
                window_minutes: None,
                resets_at_ms: Some(u64::MAX),
            }),
        );
        assert!(records.next().is_none());
    }
}
