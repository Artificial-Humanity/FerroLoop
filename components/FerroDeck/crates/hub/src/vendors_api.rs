//! The standalone pin predates the Catalog and CLI launch registries. Use its adapter
//! ids and discovery's model sources. Spin-up can register a non-hosted session.
//! Opening a tmux shell does not launch a vendor adapter.

use std::collections::BTreeSet;
use std::time::SystemTime;

use fl_core::telemetry::AdapterKind;
use serde_json::{Value, json};

use crate::discovery::{CachedModel, ModelSource, built_in_models, model_cache};
use crate::{HttpRequest, HttpResponse, HubAuthority, HubState, api, session_actions};

// Wire limits of the integrated VendorCatalog and FerroDeck's reader.
const MAX_ID_BYTES: usize = 128;
const MAX_LABEL_BYTES: usize = 256;
const MAX_MODELS: usize = 256;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

pub(crate) fn route(
    state: &HubState,
    authority: &HubAuthority,
    req: &HttpRequest,
) -> Option<HttpResponse> {
    let suffix = req.path.strip_prefix("/api/v1/vendors")?;
    let rest = match suffix {
        "" => None,
        _ => Some(suffix.strip_prefix('/')?),
    };
    if req.method != "GET" {
        return Some(
            HttpResponse::json(405, json!({"error": "vendors takes only GET"}))
                .with_header("Allow", "GET"),
        );
    }
    let Some(rest) = rest else {
        return Some(HttpResponse::json(200, vendor_list()));
    };
    let Some(raw) = rest
        .strip_suffix("/catalog")
        .filter(|s| !s.is_empty() && !s.contains('/'))
    else {
        return Some(HttpResponse::json(404, json!({"error": "not found"})));
    };
    // Keep the integrated refresh contract. Only session discovery probes live vendors.
    match req.query.get("refresh").map(String::as_str) {
        None | Some("0" | "false") => {}
        Some("1" | "true") if authority.is_owner() => {}
        Some("1" | "true") => {
            return Some(HttpResponse::json(
                403,
                json!({"error": "owner authority required"}),
            ));
        }
        Some(_) => {
            return Some(HttpResponse::json(
                400,
                json!({"error": "`refresh` must be 1 or 0"}),
            ));
        }
    }
    let mut id = api::percent_decode(raw);
    let Some(kind) = AdapterKind::from_wire(&id.trim().to_ascii_lowercase()) else {
        if id.len() > MAX_ID_BYTES {
            id.truncate(id.floor_char_boundary(MAX_ID_BYTES));
            id.push_str("...");
        }
        return Some(HttpResponse::json(
            404,
            json!({"error": format!("unknown vendor `{id}`")}),
        ));
    };
    Some(HttpResponse::json(200, catalog(state, kind)))
}

fn vendor_list() -> Value {
    let mut kinds = AdapterKind::ALL.to_vec();
    kinds.sort_unstable_by_key(|kind| kind.as_wire());
    let vendors: Vec<_> = kinds
        .into_iter()
        .map(|kind| {
            let id = kind.as_wire();
            let (label, colour) = match kind {
                AdapterKind::Antigravity => ("Google Antigravity", "violet"),
                AdapterKind::Claude => ("Claude Code CLI", "orange"),
                AdapterKind::Codex => ("OpenAI Codex", "teal"),
                AdapterKind::Grok => ("xAI Grok", "amber"),
                AdapterKind::Muse => ("Muse Code", "cyan"),
            };
            let mut capabilities = vec!["catalog"];
            if crate::lifecycle::SPIN_UP_VENDORS.contains(&id) {
                capabilities.push("register");
            }
            json!({"id": id, "label": label, "colour": colour, "capabilities": capabilities})
        })
        .collect();
    json!({"vendors": vendors})
}

fn catalog(state: &HubState, kind: AdapterKind) -> Value {
    let home = state
        .config
        .home_override
        .clone()
        .or_else(|| std::env::var_os("HOME").map(Into::into));
    let built_in = json!({"source": "built_in", "observed_at_ms": null, "max_age_ms": null});
    let mut source = built_in.clone();
    let mut error = Value::Null;
    let models = match model_cache(kind, home.as_deref()) {
        Ok(Some(cache)) => {
            let observed = cache
                .observed_at
                .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map(|age| age.as_millis())
                .filter(|&ms| ms <= u128::from(MAX_SAFE_INTEGER));
            let (name, max_age) = match cache.source {
                ModelSource::File => ("cache", None),
                ModelSource::Live { max_age } => ("live", Some(max_age.as_millis())),
            };
            source = json!({"source": name, "observed_at_ms": observed, "max_age_ms": max_age});
            cache.models
        }
        missing => {
            if let Err(err) = missing {
                let kind = match err.kind() {
                    std::io::ErrorKind::InvalidData => "protocol",
                    _ => "transport",
                };
                error =
                    json!({"kind": kind, "message": "the vendor model cache could not be read"});
            }
            built_in_models(kind)
                .iter()
                .map(|id| CachedModel::from_id(id))
                .collect()
        }
    };
    let mut seen = BTreeSet::new();
    let models: Vec<_> = models
        .into_iter()
        .filter_map(|model| {
            let id = session_actions::validate_model(&model.id).ok()?;
            if id.len() > MAX_ID_BYTES || !seen.insert(id.clone()) {
                return None;
            }
            let label = model.label.filter(|s| s.len() <= MAX_LABEL_BYTES);
            let window = model
                .context_window
                .filter(|n| (1..=MAX_SAFE_INTEGER).contains(n));
            // The standalone runtime accepts no effort, permission, or window selection.
            // An override recorded by session settings is not a launch option.
            Some(json!({
                "id": id, "label": label, "is_default": false,
                "efforts": [], "default_effort": null, "effort_required": false,
                "context_window": window, "selectable_windows": []
            }))
        })
        .take(MAX_MODELS)
        .collect();
    json!({
        "vendor": kind.as_wire(), "stale": !error.is_null(), "error": error,
        "models": models, "models_source": source,
        "permission_modes": [], "permission_presets": [], "permission_source": built_in,
    })
}

#[cfg(test)]
mod tests {
    use crate::{HttpRequest, HttpResponse, HubServerConfig, HubState, handle_http_request};
    use fl_core::telemetry::AdapterKind;
    use serde_json::{Value, json};
    use std::fs;
    use tempfile::TempDir;

    fn hub(home: &TempDir) -> HubState {
        HubState::new(HubServerConfig {
            home_override: Some(home.path().into()),
            repo_root: home.path().into(),
            store_path: home.path().join("store.redb"),
            owner_token: Some("test-owner".into()),
            peer_token: Some("test-peer".into()),
            ..Default::default()
        })
    }

    fn get(state: &HubState, path: &str) -> HttpResponse {
        handle_http_request(
            state,
            &HttpRequest::new("GET", path).with_header("Authorization", "Bearer test-peer"),
        )
    }

    fn spin_up(state: &HubState, vendor: &str, model: &Value, hosted: bool) -> HttpResponse {
        handle_http_request(
            state,
            &HttpRequest::new("POST", "/api/v1/sessions/spin-up")
                .with_header("Authorization", "Bearer test-owner")
                .with_json_body(&json!({
                    "persona": format!("fixture-{vendor}"), "project": "fixture",
                    "role": "assistant", "vendor": vendor, "model": model, "hosted": hosted
                })),
        )
    }

    #[test]
    fn standalone_vendors_offer_catalogs_and_registration_without_launch() {
        use fl_core::store::AgentRegistry;

        let home = TempDir::new().unwrap();
        let state = hub(&home);
        let response = get(&state, "/api/v1/vendors");
        assert_eq!(response.status, 200);
        let body = response.json_value().unwrap();
        let vendors = body["vendors"].as_array().unwrap();
        let mut expected: Vec<_> = AdapterKind::ALL.iter().map(|kind| kind.as_wire()).collect();
        expected.sort_unstable();
        assert_eq!(vendors.len(), expected.len());
        for (vendor, id) in vendors.iter().zip(expected) {
            assert_eq!(vendor["id"], id);
            assert!(vendor["label"].is_string());
            assert!(vendor["colour"].is_string());
            assert_eq!(vendor["capabilities"], json!(["catalog", "register"]));
            let catalog = get(&state, &format!("/api/v1/vendors/{id}/catalog"));
            assert_eq!(catalog.status, 200);
            let catalog = catalog.json_value().unwrap();
            assert_eq!(catalog["vendor"], id);
            assert_eq!(catalog["models_source"]["source"], "built_in");
            assert_eq!(catalog["permission_modes"], json!([]));
            assert_eq!(catalog["permission_presets"], json!([]));
            let models = catalog["models"].as_array().unwrap();
            assert!(!models.is_empty(), "{id}");
            for model in models {
                assert!(model["id"].is_string());
                assert_eq!(model["efforts"], json!([]));
                assert_eq!(model["effort_required"], false);
                assert_eq!(model["selectable_windows"], json!([]));
            }
            let persona = format!("fixture-{id}");
            let response = spin_up(&state, id, &models[0]["id"], false);
            assert_eq!(response.status, 200, "{id}");
            let session = response.json_value().unwrap();
            assert_eq!(session["hosted"], false);
            let store = state.open_store().unwrap();
            assert!(store.agent_by_name(&persona).unwrap().is_some());
            let record = crate::lifecycle::find_hosted_session(
                &*store,
                &[session["session_id"].as_str().unwrap()],
            )
            .unwrap()
            .unwrap();
            assert_eq!(record.vendor, id);
            assert_eq!(record.model.as_deref(), models[0]["id"].as_str());
            assert!(!record.hosted && !record.runtime_spawned);
        }
    }

    #[test]
    fn unknown_vendor_is_neither_catalogued_nor_admitted() {
        let home = TempDir::new().unwrap();
        let state = hub(&home);
        let response = get(&state, "/api/v1/vendors/unknown/catalog");
        assert_eq!(response.status, 404);
        assert_eq!(
            response.json_value().unwrap()["error"],
            "unknown vendor `unknown`"
        );
        assert_eq!(spin_up(&state, "unknown", &Value::Null, false).status, 400);
    }

    #[test]
    fn catalog_respects_cache_omissions_and_omits_unlaunchable_efforts() {
        let home = TempDir::new().unwrap();
        let state = hub(&home);
        let dir = home.path().join(".codex");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("config.toml"), "model = 'retired'").unwrap();
        fs::write(
            dir.join("models_cache.json"),
            json!({"models": [
                {"slug": "retired", "visibility": "hide"},
                {"slug": "listed", "visibility": "list", "display_name": "Listed",
                 "supported_reasoning_levels": [{"effort":"high"}, "low", "high", "unsupported"],
                 "default_reasoning_level": "low", "context_window": 12345},
                {"slug": "listed", "visibility": "list"}
            ]})
            .to_string(),
        )
        .unwrap();
        let response = get(&state, "/api/v1/vendors/%43ODEX/catalog?refresh=0");
        assert_eq!(response.status, 200);
        let catalog = response.json_value().unwrap();
        assert_eq!(catalog["vendor"], "codex");
        assert_eq!(catalog["models_source"]["source"], "cache");
        assert_eq!(
            catalog["models"],
            json!([{
                "id": "listed", "label": "Listed", "is_default": false,
                "efforts": [], "default_effort": null, "effort_required": false,
                "context_window": 12345, "selectable_windows": []
            }])
        );
        assert_eq!(catalog["permission_modes"], json!([]));
        assert_eq!(catalog["permission_presets"], json!([]));
        assert_eq!(
            catalog["permission_source"],
            json!({
                "source": "built_in", "observed_at_ms": null, "max_age_ms": null
            })
        );
        assert_eq!(catalog["stale"], false);
        assert_eq!(catalog.get("error"), Some(&Value::Null));
    }

    #[test]
    fn empty_and_malformed_model_caches_are_distinct() {
        let home = TempDir::new().unwrap();
        let state = hub(&home);
        let dir = home.path().join(".codex");
        fs::create_dir(&dir).unwrap();
        let cache = dir.join("models_cache.json");
        let catalog = || {
            get(&state, "/api/v1/vendors/codex/catalog")
                .json_value()
                .unwrap()
        };
        let defaults = catalog();
        fs::write(
            &cache,
            r#"{"models":[{"slug":"retired","visibility":"hide"}]}"#,
        )
        .unwrap();
        let empty = catalog();
        assert_eq!(empty["models"], json!([]));
        assert_eq!(empty["models_source"]["source"], "cache");
        assert_eq!(empty["stale"], false);
        fs::write(&cache, "{").unwrap();
        let fallback = catalog();
        assert_eq!(fallback["models"], defaults["models"]);
        assert_eq!(fallback["models_source"], defaults["models_source"]);
        assert_eq!(fallback["stale"], true);
        assert_eq!(fallback["error"]["kind"], "protocol");
        assert!(!fallback.to_string().contains(home.path().to_str().unwrap()));
    }

    #[test]
    fn authenticated_reads_and_owner_only_refresh_follow_the_hub_contract() {
        let home = TempDir::new().unwrap();
        let state = hub(&home);
        let path = "/api/v1/vendors/grok/catalog";
        for route in ["/api/v1/vendors", path] {
            let request = HttpRequest::new("GET", route);
            assert_eq!(handle_http_request(&state, &request).status, 401);
            let post =
                HttpRequest::new("POST", route).with_header("Authorization", "Bearer test-owner");
            let response = handle_http_request(&state, &post);
            assert_eq!(response.status, 405);
            assert!(response.headers.contains(&("Allow".into(), "GET".into())));
        }
        assert_eq!(get(&state, &format!("{path}?refresh=yes")).status, 400);
        assert_eq!(get(&state, &format!("{path}?refresh=true")).status, 403);
        assert_eq!(get(&state, "/api/v1/vendors//catalog").status, 404);
        assert_eq!(get(&state, "/api/v1/vendors/a/b/catalog").status, 404);
        let original = get(&state, path).json_value().unwrap();
        assert_eq!(original["models_source"]["source"], "built_in");
        fs::create_dir(home.path().join(".grok")).unwrap();
        fs::write(
            home.path().join(".grok/models_cache.json"),
            json!({"models": {
                "omitted": {"info": {"hidden": true}},
                "current": {"info": {"context_window": 8000}}
            }})
            .to_string(),
        )
        .unwrap();
        let request = HttpRequest::new("GET", format!("{path}?refresh=1"))
            .with_header("Authorization", "Bearer test-owner");
        let response = handle_http_request(&state, &request);
        assert_eq!(response.status, 200);
        let refreshed = response.json_value().unwrap();
        assert_eq!(refreshed["models_source"]["source"], "cache");
        assert_eq!(refreshed["models"].as_array().unwrap().len(), 1);
        assert_eq!(refreshed["models"][0]["id"], "current");
        assert_eq!(refreshed["models"][0]["context_window"], 8000);
    }

    #[test]
    fn legacy_spin_up_accepts_blank_effort_but_refuses_a_supplied_level() {
        let home = TempDir::new().unwrap();
        let state = hub(&home);
        // The pinned CLI constructs this public type with an exhaustive literal.
        let legacy = crate::lifecycle::SpinUpRequest {
            persona: "fixture".into(),
            project: "fixture".into(),
            role: "assistant".into(),
            vendor: "codex".into(),
            model: None,
            node_id: None,
            hosted: Some(true),
            cwd: None,
        };
        let mut body = json!(legacy);
        body["thinking_level"] = json!("high");
        let req = HttpRequest::new("POST", "/api/v1/sessions/spin-up")
            .with_header("Authorization", "Bearer test-owner");
        let response = handle_http_request(&state, &req.clone().with_json_body(&body));
        assert_eq!(response.status, 400);
        assert!(
            response.json_value().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("thinking_level")
        );
        for level in [Value::Null, json!(""), json!("  \t\n")] {
            body["thinking_level"] = level;
            let response = handle_http_request(&state, &req.clone().with_json_body(&body));
            assert_eq!(response.status, 200, "{body}");
        }
    }

    #[test]
    fn settings_validate_model_and_effort_and_keep_legacy_overrides() {
        let home = TempDir::new().unwrap();
        let state = hub(&home);
        assert_eq!(spin_up(&state, "codex", &Value::Null, true).status, 200);
        let settings = |body| {
            let req = HttpRequest::new("POST", "/api/v1/sessions/codex:fixture-codex/model")
                .with_header("Authorization", "Bearer test-owner")
                .with_json_body(&body);
            handle_http_request(&state, &req)
        };
        for invalid in [
            json!({"model": "two\nlines"}),
            json!({"model": "custom", "thinking_level": "unsupported"}),
        ] {
            assert_eq!(settings(invalid).status, 400);
        }
        assert!(state.session_model_override("fixture-codex").is_none());
        let response = settings(json!({"model": "custom", "thinking_level": "HIGH"}));
        assert_eq!(response.status, 200);
        let body = response.json_value().unwrap();
        assert_eq!(body["thinking_level"], "high");
        assert_eq!(body["method"], "override-only");
    }
}
