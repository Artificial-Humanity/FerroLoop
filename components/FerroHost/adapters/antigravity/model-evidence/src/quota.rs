//! Antigravity language-server quota responses and quota override fields.

use serde_json::Value;

/// Plan and raw windows from an Antigravity compatibility quota override.
#[derive(Debug)]
pub struct OverrideAllowance<'a> {
    pub tier: Option<&'a str>,
    pub primary: Option<&'a Value>,
    pub weekly: Option<&'a Value>,
    pub primary_default_minutes: Option<u64>,
}

/// The first matching shape is authoritative, including null or malformed fields.
pub fn override_allowance(value: &Value) -> OverrideAllowance<'_> {
    let (root, primary_key, weekly_key, primary_default_minutes) =
        if let Some(allowance) = value.get("allowance") {
            (allowance, "window", "weekly", None)
        } else if value.get("window").is_some() || value.get("weekly").is_some() {
            (value, "window", "weekly", None)
        } else {
            (value, "primary_window", "secondary_window", Some(300))
        };
    OverrideAllowance {
        tier: root
            .get("tier")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty()),
        primary: root.get(primary_key),
        weekly: root.get(weekly_key),
        primary_default_minutes,
    }
}

/// One bucket from `RetrieveUserQuotaSummary`.
#[derive(Debug)]
pub struct QuotaBucket {
    pub id: String,
    pub window: String,
    pub used_percent: f64,
    pub reset_time: Option<String>,
}

/// One model's `quotaInfo` from `GetUserStatus`.
#[derive(Debug)]
pub struct ModelQuota {
    pub model_id: String,
    pub used_percent: f64,
    pub reset_time: Option<String>,
}

/// The plan tier and per-model quota evidence from `GetUserStatus`.
#[derive(Debug, Default)]
pub struct UserStatusQuota {
    pub tier: Option<String>,
    pub models: Vec<ModelQuota>,
}

#[derive(Debug, Clone, PartialEq)]
struct LiveBucket {
    id: String,
    window: String,
    used_percent: f64,
    resets_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
struct LiveModelQuota {
    model_id: String,
    used_percent: f64,
    resets_at_ms: Option<u64>,
}

/// Quota evidence from both native language-server responses, with normalized reset times.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LiveQuota {
    buckets: Vec<LiveBucket>,
    models: Vec<LiveModelQuota>,
    tier: Option<String>,
}

/// One applicable native quota window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiveQuotaWindow {
    pub used_percent: f64,
    pub window_minutes: u64,
    pub resets_at_ms: Option<u64>,
}

/// The plan tier and remaining active windows for a selected model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SelectedQuota<'a> {
    pub tier: Option<&'a str>,
    pub primary_window: Option<LiveQuotaWindow>,
    pub secondary_window: Option<LiveQuotaWindow>,
}

impl LiveQuota {
    /// Decode both responses with the caller's reset timestamp normalization.
    pub fn from_responses(
        summary: Option<&str>,
        status: Option<&str>,
        parse_reset_ms: impl Fn(&str) -> Option<u64>,
    ) -> Self {
        let buckets = summary
            .and_then(parse_summary)
            .unwrap_or_default()
            .into_iter()
            .map(|bucket| LiveBucket {
                id: bucket.id,
                window: bucket.window,
                used_percent: bucket.used_percent,
                resets_at_ms: bucket.reset_time.as_deref().and_then(&parse_reset_ms),
            })
            .collect();
        let status = status.and_then(parse_user_status).unwrap_or_default();
        let models = status
            .models
            .into_iter()
            .map(|model| LiveModelQuota {
                model_id: model.model_id,
                used_percent: model.used_percent,
                resets_at_ms: model.reset_time.as_deref().and_then(&parse_reset_ms),
            })
            .collect();
        Self {
            buckets,
            models,
            tier: status.tier,
        }
    }

    /// Whether both responses contained no plan, buckets or model limits.
    pub fn is_empty(&self) -> bool {
        self.tier.is_none() && self.buckets.is_empty() && self.models.is_empty()
    }

    /// Select the first active windows from the model's shared quota family.
    pub fn select(&self, model: Option<&str>, now_ms: u64) -> Option<SelectedQuota<'_>> {
        let is_live = |reset: Option<u64>| reset.is_none_or(|r| r > now_ms);
        let prefix = match model {
            Some(m) if m.starts_with("claude-") || m.starts_with("gpt-") => "3p-",
            _ => "gemini-",
        };
        let window = |name: &str, window_minutes| {
            self.buckets
                .iter()
                .find(|b| b.id.starts_with(prefix) && b.window == name && is_live(b.resets_at_ms))
                .map(|b| LiveQuotaWindow {
                    used_percent: b.used_percent,
                    window_minutes,
                    resets_at_ms: b.resets_at_ms,
                })
        };
        let mut primary_window = window("5h", 300);
        let secondary_window = window("weekly", 10_080);
        // Consider only the first exact or thinking-suffixed model entry. It replaces the
        // shared 5h bucket only with a future reset later than the shared reset, if known.
        if let Some(entry) = model.and_then(|model| self.model_quota(model))
            && is_live(entry.resets_at_ms)
            && entry.resets_at_ms > primary_window.as_ref().and_then(|w| w.resets_at_ms)
        {
            primary_window = Some(LiveQuotaWindow {
                used_percent: entry.used_percent,
                window_minutes: 300,
                resets_at_ms: entry.resets_at_ms,
            });
        }
        if self.tier.is_none() && primary_window.is_none() && secondary_window.is_none() {
            return None;
        }
        Some(SelectedQuota {
            tier: self.tier.as_deref(),
            primary_window,
            secondary_window,
        })
    }

    fn model_quota(&self, model: &str) -> Option<&LiveModelQuota> {
        self.models.iter().find(|entry| {
            entry.model_id == model
                || entry
                    .model_id
                    .strip_prefix(model)
                    .and_then(|rest| rest.strip_prefix('-'))
                    .is_some_and(super::is_effort)
        })
    }
}

/// Protobuf JSON omits zero. A present reset field supplies that default when
/// the remaining fraction is missing or is not a JSON number.
fn used_percent_of(entry: &Value) -> Option<f64> {
    let remaining = match entry.get("remainingFraction").and_then(Value::as_f64) {
        Some(fraction) => fraction,
        None if entry.get("resetTime").is_some() => 0.0,
        None => return None,
    };
    Some((1.0 - remaining).clamp(0.0, 1.0) * 100.0)
}

fn reset_time(entry: &Value) -> Option<String> {
    entry
        .get("resetTime")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

/// Decode a `RetrieveUserQuotaSummary` response in native group and bucket order.
pub fn parse_summary(body: &str) -> Option<Vec<QuotaBucket>> {
    let doc: Value = serde_json::from_str(body).ok()?;
    let root = doc.get("response").unwrap_or(&doc);
    let groups = root.get("groups")?.as_array()?;
    Some(
        groups
            .iter()
            .filter_map(|group| group.get("buckets").and_then(Value::as_array))
            .flatten()
            .filter_map(|bucket| {
                let id = bucket.get("bucketId").and_then(Value::as_str)?.to_string();
                let window = bucket
                    .get("window")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .or_else(|| id.rsplit_once('-').map(|(_, tail)| tail.to_string()))?;
                Some(QuotaBucket {
                    used_percent: used_percent_of(bucket)?,
                    reset_time: reset_time(bucket),
                    id,
                    window,
                })
            })
            .collect(),
    )
}

/// Decode quota evidence from a `GetUserStatus` response.
pub fn parse_user_status(body: &str) -> Option<UserStatusQuota> {
    let doc: Value = serde_json::from_str(body).ok()?;
    let root = doc.get("response").unwrap_or(&doc);
    let status = root.get("userStatus").unwrap_or(root);
    Some(UserStatusQuota {
        tier: parse_tier(status),
        models: parse_model_quotas(status),
    })
}

fn parse_tier(status: &Value) -> Option<String> {
    let info = status.pointer("/planStatus/planInfo")?;
    let text = |key: &str| {
        info.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    text("planName").map(str::to_ascii_lowercase).or_else(|| {
        text("teamsTier").map(|tier| {
            tier.strip_prefix("TEAMS_TIER_")
                .unwrap_or(tier)
                .to_ascii_lowercase()
        })
    })
}

fn parse_model_quotas(status: &Value) -> Vec<ModelQuota> {
    let Some(configs) = status
        .pointer("/cascadeModelConfigData/clientModelConfigs")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    configs
        .iter()
        .filter_map(|entry| {
            let info = entry.get("quotaInfo")?;
            Some(ModelQuota {
                model_id: entry.get("modelId").and_then(Value::as_str)?.to_string(),
                used_percent: used_percent_of(info)?,
                reset_time: reset_time(info),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_windows_preserve_native_order_and_reset_boundaries() {
        let summary = r#"{"groups":[{"buckets":[
            {"bucketId":"Gemini-5h","remainingFraction":0},
            {"bucketId":"gemini-first-5h","remainingFraction":0,"resetTime":"100"},
            {"bucketId":"gemini-second-5h","remainingFraction":0.75},
            {"bucketId":"gemini-third-5h","remainingFraction":1,"resetTime":"999"},
            {"bucketId":"gemini-weekly","remainingFraction":0.5,"resetTime":"invalid"},
            {"bucketId":"3p-5h","remainingFraction":0.5,"resetTime":"550"}
        ]}]}"#;
        let status = r#"{"userStatus":{"cascadeModelConfigData":{"clientModelConfigs":[
            {"modelId":"gemini-demo-extra","quotaInfo":{"remainingFraction":0}},
            {"modelId":"gemini-demo-medium","quotaInfo":{"remainingFraction":0.25,"resetTime":"200"}},
            {"modelId":"gemini-demo","quotaInfo":{"remainingFraction":1,"resetTime":"300"}},
            {"modelId":"gemini-expired-low","quotaInfo":{"remainingFraction":0,"resetTime":"100"}},
            {"modelId":"gemini-expired","quotaInfo":{"remainingFraction":1,"resetTime":"400"}},
            {"modelId":"gemini-unknown-high","quotaInfo":{"remainingFraction":0,"resetTime":"invalid"}},
            {"modelId":"gemini-unknown","quotaInfo":{"remainingFraction":1,"resetTime":"400"}},
            {"modelId":"claude-demo-low","quotaInfo":{"remainingFraction":0,"resetTime":"550"}}
        ]}}}"#;
        let live = LiveQuota::from_responses(Some(summary), Some(status), |text| text.parse().ok());
        let window = |used_percent, window_minutes, resets_at_ms| {
            Some(LiveQuotaWindow {
                used_percent,
                window_minutes,
                resets_at_ms,
            })
        };
        let shared = live.select(None, 100).unwrap();
        assert_eq!(shared.primary_window, window(25.0, 300, None));
        assert_eq!(shared.secondary_window, window(50.0, 10_080, None));
        assert_eq!(
            live.select(None, 99).unwrap().primary_window,
            window(100.0, 300, Some(100))
        );
        for model in ["gemini-expired", "gemini-unknown", "Claude-demo"] {
            assert_eq!(live.select(Some(model), 100), Some(shared), "{model}");
        }
        let specific = live.select(Some("gemini-demo"), 100).unwrap();
        assert_eq!(specific.primary_window, window(75.0, 300, Some(200)));
        assert_eq!(specific.secondary_window, shared.secondary_window);
        let models_only = LiveQuota::from_responses(None, Some(status), |text| text.parse().ok());
        assert!(!models_only.is_empty());
        assert_eq!(models_only.select(None, 100), None);
        assert_eq!(
            models_only
                .select(Some("gemini-demo"), 100)
                .unwrap()
                .primary_window,
            specific.primary_window
        );
        for model in ["claude-demo", "gpt-demo"] {
            let third_party = live.select(Some(model), 100).unwrap();
            assert_eq!(third_party.primary_window, window(50.0, 300, Some(550)));
            assert_eq!(third_party.secondary_window, None);
            assert_eq!(live.select(Some(model), 550), None);
        }
    }

    #[test]
    fn preserves_reset_text_and_uses_field_presence_for_missing_fractions() {
        let summary = r#"{"response":{"groups":[{"buckets":[
            {"bucketId":" gemini-5h ","window":"","remainingFraction":0.25,"resetTime":" time. "},
            {"bucketId":"gemini-5h","remainingFraction":"0.25"},
            {"bucketId":"gemini-weekly","remainingFraction":"NaN","resetTime":null},
            {"bucketId":"gemini-5h","remainingFraction":true,"resetTime":9}
        ]}]}}"#;
        let buckets = parse_summary(summary).unwrap();
        assert_eq!(buckets.len(), 3);
        assert_eq!(buckets[0].id, " gemini-5h ");
        assert_eq!(buckets[0].window, "");
        assert_eq!(buckets[0].used_percent, 75.0);
        assert_eq!(buckets[0].reset_time.as_deref(), Some(" time. "));
        assert_eq!(buckets[1].window, "weekly");
        assert_eq!(buckets[2].window, "5h");
        for bucket in &buckets[1..] {
            assert_eq!(bucket.used_percent, 100.0);
            assert_eq!(bucket.reset_time, None);
        }

        let status = r#"{"response":{"userStatus":{"cascadeModelConfigData":{"clientModelConfigs":[
            {"modelId":" padded ","quotaInfo":{"remainingFraction":null,"resetTime":""}},
            {"modelId":"ignored","quotaInfo":{"remainingFraction":"NaN"}}
        ]}}}}"#;
        let models = parse_user_status(status).unwrap().models;
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model_id, " padded ");
        assert_eq!(models[0].used_percent, 100.0);
        assert_eq!(models[0].reset_time.as_deref(), Some(""));
    }
}
