//! Lexical paths, record fields, and quota selection for Grok account billing logs.

use std::path::{Path, PathBuf};

use serde_json::Value;

const BILLING_EVENT: &str = "billing: fetched credits config";

pub fn billing_log_path(home: &Path) -> PathBuf {
    home.join(".grok").join("logs").join("unified.jsonl")
}

/// A matched billing event with access to its original fields.
pub struct BillingRecord(Value);

impl BillingRecord {
    pub fn observed_at(&self) -> Option<&Value> {
        self.0.get("time").or_else(|| self.0.get("timestamp"))
    }

    pub fn tier(&self) -> Option<&str> {
        self.0
            .pointer("/ctx/subscriptionTier")
            .and_then(Value::as_str)
            .filter(|tier| !tier.is_empty())
    }

    pub fn credit_usage_percent(&self) -> Option<&Value> {
        self.0.pointer("/ctx/config/creditUsagePercent")
    }

    pub fn reset_at(&self) -> Option<&str> {
        self.0
            .pointer("/ctx/config/currentPeriod/end")
            .and_then(Value::as_str)
            .or_else(|| {
                self.0
                    .pointer("/ctx/config/billingPeriodEnd")
                    .and_then(Value::as_str)
            })
    }
}

/// Read matching events in log order from the caller-supplied text.
pub fn billing_records(raw: &str) -> impl Iterator<Item = BillingRecord> + '_ {
    raw.lines().filter_map(|line| {
        let trimmed = line.trim();
        if !trimmed.contains(BILLING_EVENT) {
            return None;
        }
        let event = serde_json::from_str::<Value>(trimmed).ok()?;
        if event.get("msg").and_then(Value::as_str) != Some(BILLING_EVENT) {
            return None;
        }
        event.get("ctx")?;
        Some(BillingRecord(event))
    })
}

#[derive(Debug, Default, PartialEq)]
pub struct BillingQuotaEvidence {
    pub tier: Option<String>,
    pub weekly_window: Option<BillingWindowEvidence>,
    pub observed_at_ms: Option<u64>,
}

#[derive(Debug, PartialEq)]
pub struct BillingWindowEvidence {
    pub used_percent: f64,
    pub window_minutes: u64,
    pub resets_at_ms: Option<u64>,
}

/// Interpret billing observations in file order. A numeric usage event replaces the
/// weekly reading even when its window has expired. Tier-only events keep that reading.
pub fn latest_billing_quota(
    raw: &str,
    now_ms: u64,
    mut parse_observed_at: impl FnMut(&Value) -> Option<u64>,
    mut parse_reset_at: impl FnMut(&str) -> Option<u64>,
) -> Option<BillingQuotaEvidence> {
    let mut quota = BillingQuotaEvidence::default();
    for record in billing_records(raw) {
        let observed_at_ms = record.observed_at().and_then(&mut parse_observed_at);
        let tier = record.tier();
        let used_percent = record.credit_usage_percent().and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_i64().map(|n| n as f64))
                .or_else(|| value.as_u64().map(|n| n as f64))
        });
        let resets_at_ms = record.reset_at().and_then(&mut parse_reset_at);
        if tier.is_none() && used_percent.is_none() {
            continue;
        }
        if let Some(tier) = tier {
            quota.tier = Some(tier.to_owned());
        }
        if let Some(used_percent) = used_percent {
            quota.weekly_window =
                resets_at_ms
                    .is_none_or(|reset| reset > now_ms)
                    .then_some(BillingWindowEvidence {
                        used_percent,
                        window_minutes: 10_080,
                        resets_at_ms,
                    });
            quota.observed_at_ms = observed_at_ms;
        } else if quota.observed_at_ms.is_none() {
            quota.observed_at_ms = observed_at_ms;
        }
    }
    (quota.tier.is_some() || quota.weekly_window.is_some()).then_some(quota)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn billing_log_path_preserves_the_supplied_home() {
        let home = Path::new("root").join("..").join("fixture");
        let expected = ["root", "..", "fixture", ".grok", "logs", "unified.jsonl"]
            .join(std::path::MAIN_SEPARATOR_STR);
        assert_eq!(
            billing_log_path(&home).as_os_str(),
            Path::new(&expected).as_os_str()
        );
    }

    #[test]
    fn billing_records_require_the_literal_prefilter_exact_message_and_context() {
        let raw = r#"
{ invalid billing: fetched credits config
{"msg":"other billing: fetched credits config","ctx":{"subscriptionTier":"ignored"}}
{"msg":"billing:\u0020fetched credits config","ctx":{"subscriptionTier":"ignored"}}
{"msg":"billing: fetched credits config"}
  {"msg":"billing: fetched credits config","ctx":{"subscriptionTier":"   "}}
{"msg":"billing: fetched credits config","ctx":{"subscriptionTier":""}}
{"msg":"billing: fetched credits config","ctx":null}
"#;
        let records: Vec<_> = billing_records(raw).collect();
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].tier(), Some("   "));
        assert_eq!(records[1].tier(), None);
        assert_eq!(records[2].tier(), None);
    }

    #[test]
    fn billing_fields_keep_raw_presence_and_alias_precedence() {
        let raw = r#"
{"msg":"billing: fetched credits config","time":null,"timestamp":99,"ctx":{"config":{"currentPeriod":{"end":15},"billingPeriodEnd":"fallback","creditUsagePercent":"65"}}}
{"msg":"billing: fetched credits config","timestamp":99,"ctx":{"config":{"currentPeriod":{"end":"invalid"},"billingPeriodEnd":"fallback","creditUsagePercent":0}}}
"#;
        let mut records = billing_records(raw);
        let first = records.next().unwrap();
        assert_eq!(first.observed_at(), Some(&Value::Null));
        assert_eq!(first.reset_at(), Some("fallback"));
        assert_eq!(first.credit_usage_percent(), Some(&json!("65")));
        let second = records.next().unwrap();
        assert_eq!(second.observed_at(), Some(&json!(99)));
        assert_eq!(second.reset_at(), Some("invalid"));
        assert_eq!(second.credit_usage_percent(), Some(&json!(0)));
        assert!(records.next().is_none());
    }

    #[test]
    fn billing_quota_parses_timestamps_in_order_before_discarding_rows_or_windows() {
        let raw = r#"
{"msg":"billing: fetched credits config","time":null,"timestamp":99,"ctx":{"config":{"creditUsagePercent":"65","currentPeriod":{"end":15},"billingPeriodEnd":"discarded-reset"}}}
{"msg":"billing: fetched credits config","time":10,"ctx":{"subscriptionTier":"SuperGrok","config":{"creditUsagePercent":20,"currentPeriod":{"end":"unparseable"},"billingPeriodEnd":"201"}}}
{"msg":"billing: fetched credits config","timestamp":20,"ctx":{"config":{"creditUsagePercent":99,"currentPeriod":{"end":"200"},"billingPeriodEnd":"201"}}}
"#;
        let calls = std::cell::RefCell::new(Vec::new());
        let quota = latest_billing_quota(
            raw,
            200,
            |value| {
                calls.borrow_mut().push(("observed", value.clone()));
                value.as_u64()
            },
            |value| {
                calls.borrow_mut().push(("reset", json!(value)));
                value.parse().ok()
            },
        );

        assert_eq!(
            calls.into_inner(),
            [
                ("observed", Value::Null),
                ("reset", json!("discarded-reset")),
                ("observed", json!(10)),
                ("reset", json!("unparseable")),
                ("observed", json!(20)),
                ("reset", json!("200")),
            ]
        );
        assert_eq!(
            quota,
            Some(BillingQuotaEvidence {
                tier: Some("SuperGrok".into()),
                weekly_window: None,
                observed_at_ms: Some(20),
            })
        );
    }

    #[test]
    fn billing_quota_merges_partial_rows_and_replaces_expired_usage() {
        let ignored = r#"{"msg":"billing: fetched credits config","time":100,"ctx":{"config":{"billingPeriodEnd":"200"}}}"#;
        let usage = r#"{"msg":"billing: fetched credits config","ctx":{"config":{"creditUsagePercent":0,"billingPeriodEnd":"201"}}}"#;
        let tier_only = r#"{"msg":"billing: fetched credits config","time":90,"ctx":{"subscriptionTier":" SuperGrok ","config":{"creditUsagePercent":"65"}}}"#;
        let expired = r#"{"msg":"billing: fetched credits config","time":80,"ctx":{"config":{"creditUsagePercent":99,"currentPeriod":{"end":"200"},"billingPeriodEnd":"201"}}}"#;
        let current = r#"{"msg":"billing: fetched credits config","ctx":{"config":{"creditUsagePercent":-2.5}}}"#;
        let fallback_timestamp = r#"{"msg":"billing: fetched credits config","time":70,"ctx":{"subscriptionTier":"SuperGrok"}}"#;
        let read = |rows: &[&str]| {
            latest_billing_quota(&rows.join("\n"), 200, Value::as_u64, |s| s.parse().ok())
        };

        assert_eq!(read(&[ignored, expired]), None);
        assert_eq!(
            read(&[ignored, usage, tier_only]),
            Some(BillingQuotaEvidence {
                tier: Some(" SuperGrok ".into()),
                weekly_window: Some(BillingWindowEvidence {
                    used_percent: 0.0,
                    window_minutes: 10_080,
                    resets_at_ms: Some(201),
                }),
                observed_at_ms: Some(90),
            })
        );
        assert_eq!(
            read(&[usage, tier_only, expired, fallback_timestamp]),
            Some(BillingQuotaEvidence {
                tier: Some("SuperGrok".into()),
                weekly_window: None,
                observed_at_ms: Some(80),
            })
        );
        assert_eq!(
            read(&[usage, tier_only, expired, current]),
            Some(BillingQuotaEvidence {
                tier: Some(" SuperGrok ".into()),
                weekly_window: Some(BillingWindowEvidence {
                    used_percent: -2.5,
                    window_minutes: 10_080,
                    resets_at_ms: None,
                }),
                observed_at_ms: None,
            })
        );
    }
}
