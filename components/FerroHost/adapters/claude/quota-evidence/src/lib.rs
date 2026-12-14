//! Native Claude Code account quota request metadata and evidence selection.

use std::path::{Path, PathBuf};

use serde_json::Value;

mod oauth;

pub use oauth::probe_oauth;

pub const AUTH_STATUS_ARGS: &[&str] = &["auth", "status", "--json"];

pub fn local_account_path(home: &Path) -> PathBuf {
    home.join(".claude.json")
}

pub fn credentials_path(home: &Path) -> PathBuf {
    home.join(".claude").join(".credentials.json")
}

#[derive(Clone, Copy)]
pub enum OAuthEndpoint {
    Usage,
    Profile,
}

impl OAuthEndpoint {
    /// Render the Claude-specific curl config lines. The caller validates the token
    /// before rendering and supplies the curl transport settings.
    pub fn curl_config_request(self, token: &str) -> String {
        let endpoint = match self {
            Self::Usage => "usage",
            Self::Profile => "profile",
        };
        format!(
            "url = \"https://api.anthropic.com/api/oauth/{endpoint}\"\nheader = \"Accept: application/json\"\nheader = \"anthropic-beta: oauth-2025-04-20\"\nheader = \"User-Agent: claude-code/2.1.312\"\nheader = \"Authorization: Bearer {token}\"\n"
        )
    }
}

/// Fields used by the quota caller, borrowed from its credentials document.
pub struct Credentials<'a> {
    pub subscription_type: Option<&'a str>,
    pub has_rate_limit_tier: bool,
    pub access_token: Option<&'a str>,
    /// The OAuth object is tried before the legacy outer document.
    pub embedded_usage: [Usage<'a>; 2],
}

pub fn credentials(value: &Value) -> Option<Credentials<'_>> {
    let oauth = value.get("claudeAiOauth")?;
    Some(Credentials {
        subscription_type: subscription_type(oauth),
        has_rate_limit_tier: string_field(oauth, "rateLimitTier").is_some(),
        access_token: string_field(oauth, "accessToken"),
        embedded_usage: [usage(oauth), usage(value)],
    })
}

/// The source of the first usable quota reading.
pub enum SelectedUsage<T> {
    Embedded(T),
    Live(T),
}

impl Credentials<'_> {
    /// Ask the caller to project embedded usage in document order before falling back to
    /// OAuth usage. The caller decides whether live requests are admitted.
    pub fn select_usage<T>(
        &self,
        allow_live: bool,
        mut project: impl FnMut(Usage<'_>) -> Option<T>,
        fetch_live: impl FnOnce(&str) -> Option<Value>,
    ) -> Option<SelectedUsage<T>> {
        if let Some(embedded) = self.embedded_usage.into_iter().find_map(&mut project) {
            return Some(SelectedUsage::Embedded(embedded));
        }
        if !allow_live || !self.has_rate_limit_tier {
            return None;
        }
        let live = fetch_live(self.access_token?)?;
        project(usage(&live)).map(SelectedUsage::Live)
    }
}

/// The local account and live profile track plan changes. Auth status and credentials
/// may still reflect the login-time plan, with auth status preferred to the chosen usage
/// tier and the credentials' subscription used as the last resort.
pub fn resolve_tier(
    local: Option<String>,
    allow_live: bool,
    credentials: Option<&Credentials<'_>>,
    fetch_profile: impl FnOnce(&str) -> Option<Value>,
    auth_tier: Option<&str>,
    usage_tier: Option<String>,
) -> Option<String> {
    let live = if allow_live && matches!(local.as_deref(), None | Some("pro")) {
        credentials
            .and_then(|credential| credential.access_token)
            .and_then(fetch_profile)
            .as_ref()
            .and_then(plan_from_profile)
    } else {
        None
    };
    live.or(local)
        .or_else(|| auth_tier.map(ToOwned::to_owned))
        .or(usage_tier)
        .or_else(|| {
            credentials
                .and_then(|credential| credential.subscription_type)
                .map(ToOwned::to_owned)
        })
}

/// The subscription field shared by credentials and auth status.
pub fn subscription_type(value: &Value) -> Option<&str> {
    string_field(value, "subscriptionType")
}

/// Plan and raw usage windows. The caller projects their values and checks expiry.
#[derive(Clone, Copy)]
pub struct Usage<'a> {
    pub tier: Option<&'a str>,
    pub five_hour: Option<&'a Value>,
    pub seven_day: Option<&'a Value>,
}

pub fn usage(value: &Value) -> Usage<'_> {
    // A present wrapper replaces the legacy window root, even when malformed.
    let root = value.get("rate_limits").unwrap_or(value);
    Usage {
        tier: root
            .get("tier")
            .or_else(|| value.get("tier"))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty()),
        five_hour: root.get("five_hour"),
        seven_day: root.get("seven_day"),
    }
}

/// The plan from the local account document's OAuth account.
pub fn local_account_plan(value: &Value) -> Option<String> {
    let account = value.get("oauthAccount")?;
    string_field(account, "organizationType")
        .and_then(plan_from_org_type)
        .or_else(|| {
            ["organizationRateLimitTier", "userRateLimitTier"]
                .into_iter()
                .filter_map(|key| string_field(account, key))
                .find_map(plan_from_rate_tier)
        })
}

/// The plan from the OAuth profile response.
pub fn plan_from_profile(profile: &Value) -> Option<String> {
    let account = profile.get("account");
    let organization = profile.get("organization");
    if account
        .and_then(|a| a.get("has_claude_max"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Some("max".to_owned());
    }
    organization
        .and_then(|o| string_field(o, "organization_type"))
        .and_then(plan_from_org_type)
        .or_else(|| {
            organization
                .and_then(|o| string_field(o, "rate_limit_tier"))
                .and_then(plan_from_rate_tier)
        })
        .or_else(|| {
            (account
                .and_then(|a| a.get("has_claude_pro"))
                .and_then(Value::as_bool)
                == Some(true))
            .then(|| "pro".to_owned())
        })
}

/// Plan name for an Anthropic organization type such as `claude_max`.
fn plan_from_org_type(text: &str) -> Option<String> {
    let plan = text.trim().to_ascii_lowercase();
    let plan = plan.strip_prefix("claude_").unwrap_or(&plan);
    matches!(plan, "max" | "pro" | "team" | "enterprise").then(|| plan.to_owned())
}

/// Plan name for a paid consumer rate-limit tier such as `default_claude_max_5x`.
fn plan_from_rate_tier(text: &str) -> Option<String> {
    let text = text.to_ascii_lowercase();
    if text.contains("claude_max") {
        Some("max".to_owned())
    } else if text.contains("claude_pro") {
        Some("pro".to_owned())
    } else {
        None
    }
}

fn string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::{Cell, RefCell};

    #[test]
    fn usage_chooses_the_first_projectable_source() {
        for (inner, outer, expected, expected_calls) in [
            (Some(1), Some(2), (false, 1), vec!["inner"]),
            (None, Some(2), (false, 2), vec!["inner", "outer"]),
            (
                None,
                None,
                (true, 3),
                vec!["inner", "outer", "fetch", "live"],
            ),
        ] {
            let document = json!({
                "claudeAiOauth": {
                    "tier": "inner",
                    "five_hour": inner,
                    "rateLimitTier": "limit",
                    "accessToken": "mock-token",
                },
                "tier": "outer",
                "five_hour": outer,
            });
            let calls = RefCell::new(Vec::new());
            let selected = credentials(&document).unwrap().select_usage(
                true,
                |reading| {
                    calls.borrow_mut().push(reading.tier.unwrap().to_owned());
                    reading.five_hour.and_then(Value::as_i64)
                },
                |token| {
                    assert_eq!(token, "mock-token");
                    calls.borrow_mut().push("fetch".to_owned());
                    Some(json!({"tier": "live", "five_hour": 3}))
                },
            );
            let source_and_value = match selected.unwrap() {
                SelectedUsage::Embedded(value) => (false, value),
                SelectedUsage::Live(value) => (true, value),
            };
            assert_eq!(source_and_value, expected);
            assert_eq!(calls.into_inner(), expected_calls);
        }
    }

    #[test]
    fn usage_requires_live_admission_rate_tier_and_token() {
        for (allow_live, rate_tier, token) in [
            (false, Some("limit"), Some("mock-token")),
            (true, None, Some("mock-token")),
            (true, Some("limit"), None),
        ] {
            let document = json!({
                "claudeAiOauth": {"rateLimitTier": rate_tier, "accessToken": token},
            });
            let selected = credentials(&document).unwrap().select_usage(
                allow_live,
                |_| None::<()>,
                |_| panic!("usage must not be fetched"),
            );
            assert!(selected.is_none());
        }
    }

    #[test]
    fn tier_prefers_fresh_plans_and_only_fetches_profile_when_needed() {
        let auth = Some("auth");
        let usage = Some("usage");
        for (local, allow_live, has_token, profile_max, auth, usage, expected, fetch) in [
            (Some("pro"), true, true, true, None, None, "max", true),
            (Some("pro"), true, true, false, auth, None, "pro", true),
            (Some("team"), true, true, true, None, None, "team", false),
            (None, true, true, true, auth, usage, "max", true),
            (None, true, true, false, auth, usage, "auth", true),
            (None, false, true, true, auth, usage, "auth", false),
            (None, true, false, true, None, usage, "usage", false),
            (None, true, false, true, None, None, "stale", false),
        ] {
            let document = json!({
                "claudeAiOauth": {
                    "subscriptionType": "stale",
                    "accessToken": has_token.then_some("mock-token"),
                },
            });
            let creds = credentials(&document);
            let fetched = Cell::new(false);
            let tier = resolve_tier(
                local.map(ToOwned::to_owned),
                allow_live,
                creds.as_ref(),
                |token| {
                    assert_eq!(token, "mock-token");
                    fetched.set(true);
                    Some(json!({"account": {"has_claude_max": profile_max}}))
                },
                auth,
                usage.map(ToOwned::to_owned),
            );
            assert_eq!(tier.as_deref(), Some(expected));
            assert_eq!(fetched.get(), fetch);
        }
    }

    #[test]
    fn account_paths_keep_the_supplied_home_lexical() {
        let home = Path::new("work").join("..").join("fixture");
        let account = ["work", "..", "fixture", ".claude.json"].join(std::path::MAIN_SEPARATOR_STR);
        assert_eq!(
            local_account_path(&home).as_os_str(),
            Path::new(&account).as_os_str()
        );
        assert_eq!(
            credentials_path(Path::new("")),
            Path::new(".claude").join(".credentials.json")
        );
    }

    #[test]
    fn credentials_limit_token_and_rate_gate_to_the_oauth_object() {
        let doc = json!({
            "claudeAiOauth": {
                "subscriptionType": "pro",
                "rateLimitTier": "default_claude_max_5x",
                "accessToken": "synthetic-token",
                "five_hour": {"utilization": 0}
            },
            "tier": "legacy"
        });
        let creds = credentials(&doc).unwrap();
        assert_eq!(creds.subscription_type, Some("pro"));
        assert!(creds.has_rate_limit_tier);
        assert!(creds.access_token == Some("synthetic-token"));
        assert_eq!(
            creds.embedded_usage[0].five_hour,
            doc.pointer("/claudeAiOauth/five_hour")
        );
        assert_eq!(creds.embedded_usage[1].tier, Some("legacy"));

        for oauth in [Value::Null, json!({"accessToken": "", "rateLimitTier": 1})] {
            let doc = json!({
                "claudeAiOauth": oauth,
                "accessToken": "synthetic-outer-token",
                "rateLimitTier": "outer",
                "subscriptionType": "outer"
            });
            let creds = credentials(&doc).unwrap();
            assert!(creds.access_token.is_none());
            assert!(!creds.has_rate_limit_tier);
            assert!(creds.subscription_type.is_none());
        }
        assert!(credentials(&json!({"accessToken": "synthetic-outer-token"})).is_none());
    }

    #[test]
    fn usage_tier_falls_back_only_when_the_nested_field_is_absent() {
        for tier in [Value::Null, json!(9), json!("")] {
            let doc = json!({
                "tier": "outer",
                "five_hour": { "utilization": 1 },
                "rate_limits": {"tier": tier, "seven_day": []}
            });
            let evidence = usage(&doc);
            assert!(evidence.tier.is_none());
            assert!(evidence.five_hour.is_none());
            assert_eq!(evidence.seven_day, doc.pointer("/rate_limits/seven_day"));
        }
        let doc = json!({"tier": "outer", "rate_limits": null});
        assert_eq!(usage(&doc).tier, Some("outer"));
    }
}
