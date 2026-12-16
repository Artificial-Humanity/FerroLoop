//! The context window of a spun-up session and the hub-wide defaults (Local Record #134):
//! settings GET and PUT, who may choose, validation on spin-up, and default resolution.

use fl_core::pr_policy::ReviewerApps;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::lifecycle;
use crate::session_actions::ModelOverride;
use crate::vendors_api::TestCatalogRegistry;
use crate::{HttpRequest, HttpResponse, HubServerConfig, HubState, handle_http_request};

const OWNER: &str = "owner-tok-secret";
const PEER: &str = "peer-tok-secret";

fn hub(tmp: &TempDir) -> HubState {
    HubState::new(HubServerConfig {
        listen: "127.0.0.1:0".into(),
        store_path: tmp.path().join("store.redb"),
        repo_root: tmp.path().to_path_buf(),
        ui_dir: None,
        owner_login: "lmcfarlin".into(),
        reviewer_apps: ReviewerApps::default(),
        owner_token: Some(OWNER.into()),
        peer_token: Some(PEER.into()),
        trust_tailscale_headers: false,
        enable_terminal: false,
        session_ttl_secs: 3600,
        home_override: Some(tmp.path().to_path_buf()),
        github: crate::github_pr::HubGithub::default(),
    })
}

fn send(
    state: &HubState,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&Value>,
) -> HttpResponse {
    let mut req =
        HttpRequest::new(method, path).with_header("Authorization", format!("Bearer {token}"));
    if let Some(body) = body {
        req = req.with_json_body(body);
    }
    let _catalog = TestCatalogRegistry::install_defaults();
    handle_http_request(state, &req)
}

fn json_of(resp: &HttpResponse) -> Value {
    serde_json::from_slice(&resp.body).unwrap_or(Value::Null)
}

fn error_of(resp: &HttpResponse) -> String {
    json_of(resp)["error"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn write_grok_cache(tmp: &TempDir) {
    let dir = tmp.path().join(".grok");
    std::fs::create_dir_all(&dir).unwrap();
    let cache = json!({"models": {
        "grok-x": {"info": {"context_window": 256_000, "context_windows": [256_000, 500_000]}},
        "grok-y": {"info": {"context_window": 256_000, "context_windows": [256_000]}},
    }});
    std::fs::write(dir.join("models_cache.json"), cache.to_string()).unwrap();
}

fn spin_up_body(persona: &str, vendor: &str, model: Option<&str>, window: Option<Value>) -> Value {
    let mut body = json!({ "persona": persona, "project": "FerroLoop", "role": "assistant", "vendor": vendor });
    if let Some(model) = model {
        body["model"] = json!(model);
    }
    if let Some(window) = window {
        body["context_window"] = window;
    }
    body
}

fn spin_up(state: &HubState, token: &str, body: &Value) -> HttpResponse {
    send(state, "POST", "/api/v1/sessions/spin-up", token, Some(body))
}

fn put_defaults(state: &HubState, token: &str, defaults: &Value) -> HttpResponse {
    send(
        state,
        "PUT",
        "/api/v1/settings",
        token,
        Some(&json!({ "context_window_defaults": defaults })),
    )
}

fn record(state: &HubState, session_id: &str) -> Value {
    let resp = send(state, "GET", "/api/v1/hosted-sessions", OWNER, None);
    assert_eq!(resp.status, 200);
    json_of(&resp)["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["session_id"] == session_id)
        .cloned()
        .unwrap()
}

#[test]
fn the_defaults_round_trip_through_settings_and_are_absent_when_empty() {
    let tmp = TempDir::new().unwrap();
    let state = hub(&tmp);
    let got = json_of(&send(&state, "GET", "/api/v1/settings", OWNER, None));
    assert!(got.get("context_window_defaults").is_none(), "{got}");

    let put = put_defaults(&state, OWNER, &json!({ "grok": 500_000 }));
    assert_eq!(put.status, 200, "{}", error_of(&put));
    assert_eq!(
        json_of(&put)["context_window_defaults"],
        json!({ "grok": 500_000 })
    );
    let got = json_of(&send(&state, "GET", "/api/v1/settings", OWNER, None));
    assert_eq!(got["context_window_defaults"], json!({ "grok": 500_000 }));
    // The file keeps it, and another patch leaves it alone.
    let other = send(
        &state,
        "PUT",
        "/api/v1/settings",
        OWNER,
        Some(&json!({ "timezone": "Asia/Tokyo" })),
    );
    assert_eq!(other.status, 200);
    assert_eq!(
        json_of(&other)["context_window_defaults"],
        json!({ "grok": 500_000 })
    );

    // null removes a vendor's default, and an empty map leaves the key out again.
    let cleared = put_defaults(&state, OWNER, &json!({ "grok": null }));
    assert_eq!(cleared.status, 200);
    assert!(json_of(&cleared).get("context_window_defaults").is_none());
}

#[test]
fn the_defaults_refuse_unselectable_vendors_and_bad_values() {
    let tmp = TempDir::new().unwrap();
    let state = hub(&tmp);
    for vendor in ["claude", "codex", "muse", "antigravity", "nope"] {
        let resp = put_defaults(&state, OWNER, &json!({ vendor: 200_000 }));
        assert_eq!(resp.status, 400, "{vendor}");
        assert!(
            error_of(&resp).contains("not selectable"),
            "{}",
            error_of(&resp)
        );
    }
    let claude = error_of(&put_defaults(
        &state,
        OWNER,
        &json!({ "claude": 1_000_000 }),
    ));
    assert!(
        claude.contains("claude's context window is not selectable yet"),
        "{claude}"
    );
    for bad in [
        json!({ "grok": 0 }),
        json!({ "grok": -1 }),
        json!({ "grok": "500k" }),
        json!({ "grok": 1.5 }),
    ] {
        assert_eq!(put_defaults(&state, OWNER, &bad).status, 400, "{bad}");
    }
    // A refused patch writes nothing.
    let got = json_of(&send(&state, "GET", "/api/v1/settings", OWNER, None));
    assert!(got.get("context_window_defaults").is_none());
}

#[test]
fn only_the_owner_changes_the_defaults_or_chooses_a_window() {
    let tmp = TempDir::new().unwrap();
    write_grok_cache(&tmp);
    let state = hub(&tmp);
    assert_eq!(
        put_defaults(&state, PEER, &json!({ "grok": 500_000 })).status,
        403
    );
    let got = json_of(&send(&state, "GET", "/api/v1/settings", PEER, None));
    assert!(got.get("context_window_defaults").is_none());

    let body = spin_up_body("ada", "grok", Some("grok-x"), Some(json!(500_000)));
    assert_eq!(spin_up(&state, PEER, &body).status, 403);
    assert!(
        lifecycle::list_hosted_sessions(&*state.open_store().unwrap())
            .unwrap()
            .is_empty()
    );
    // A Peer may still spin up without choosing one.
    let plain = spin_up_body("ada", "grok", Some("grok-x"), None);
    assert_eq!(spin_up(&state, PEER, &plain).status, 200);
}

#[test]
fn a_chosen_window_is_validated_recorded_and_shown() {
    let tmp = TempDir::new().unwrap();
    write_grok_cache(&tmp);
    let state = hub(&tmp);
    let resp = spin_up(
        &state,
        OWNER,
        &spin_up_body("ada", "grok", Some("grok-x"), Some(json!(500_000))),
    );
    assert_eq!(resp.status, 200, "{}", error_of(&resp));
    assert_eq!(json_of(&resp)["context_window"], 500_000);
    assert_eq!(record(&state, "grok:ada")["context_window"], 500_000);

    // Without one, neither the response nor the record carries the key.
    let none = spin_up(
        &state,
        OWNER,
        &spin_up_body("bob", "grok", Some("grok-x"), None),
    );
    assert_eq!(none.status, 200);
    assert!(json_of(&none).get("context_window").is_none());
    assert!(record(&state, "grok:bob").get("context_window").is_none());
}

#[test]
fn a_refused_window_is_a_400_that_names_why_and_registers_nothing() {
    let tmp = TempDir::new().unwrap();
    write_grok_cache(&tmp);
    let state = hub(&tmp);
    let cases = [
        (
            spin_up_body("ada", "grok", Some("grok-x"), Some(json!(400_000))),
            "256000, 500000",
        ),
        (
            spin_up_body("ada", "grok", Some("grok-unlisted"), Some(json!(256_000))),
            "is not in Grok's model list",
        ),
        (
            spin_up_body("ada", "grok", None, Some(json!(256_000))),
            "name a model",
        ),
        (
            spin_up_body("ada", "claude", Some("opus[1m]"), Some(json!(1_000_000))),
            "not selectable yet",
        ),
        (
            spin_up_body("ada", "codex", None, Some(json!(272_000))),
            "codex's context window is not selectable",
        ),
        (
            spin_up_body("ada", "grok", Some("grok-x"), Some(json!(0))),
            "positive",
        ),
        (
            spin_up_body("ada", "grok", Some("grok-x"), Some(json!("500k"))),
            "positive integer",
        ),
        (
            spin_up_body("ada", "grok", Some("grok-x"), Some(json!(-5))),
            "positive integer",
        ),
        (
            spin_up_body("ada", "grok", Some("grok-x"), Some(json!(2.5))),
            "positive integer",
        ),
    ];
    for (body, want) in cases {
        let resp = spin_up(&state, OWNER, &body);
        assert_eq!(resp.status, 400, "{body}");
        assert!(
            error_of(&resp).contains(want),
            "{body}: {}",
            error_of(&resp)
        );
    }
    assert!(
        lifecycle::list_hosted_sessions(&*state.open_store().unwrap())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_default_applies_only_when_it_suits_the_model_and_never_fails_a_spin_up() {
    let tmp = TempDir::new().unwrap();
    write_grok_cache(&tmp);
    let state = hub(&tmp);
    assert_eq!(
        put_defaults(&state, OWNER, &json!({ "grok": 500_000 })).status,
        200
    );

    // grok-x offers 500k: the default is used.
    let used = spin_up(
        &state,
        PEER,
        &spin_up_body("ada", "grok", Some("grok-x"), None),
    );
    assert_eq!(used.status, 200, "{}", error_of(&used));
    assert_eq!(json_of(&used)["context_window"], 500_000);
    assert_eq!(record(&state, "grok:ada")["context_window"], 500_000);

    // An explicit choice wins over the default.
    let explicit = spin_up(
        &state,
        OWNER,
        &spin_up_body("bob", "grok", Some("grok-x"), Some(json!(256_000))),
    );
    assert_eq!(json_of(&explicit)["context_window"], 256_000);

    // grok-y does not offer it, an unlisted model and no model have no list: all ignored.
    for (persona, model) in [
        ("cy", Some("grok-y")),
        ("dee", Some("grok-unlisted")),
        ("eve", None),
    ] {
        let resp = spin_up(&state, OWNER, &spin_up_body(persona, "grok", model, None));
        assert_eq!(resp.status, 200, "{persona}: {}", error_of(&resp));
        assert!(json_of(&resp).get("context_window").is_none(), "{persona}");
    }

    // Another vendor has no default.
    let codex = spin_up(&state, OWNER, &spin_up_body("fay", "codex", None, None));
    assert_eq!(codex.status, 200);
    assert!(json_of(&codex).get("context_window").is_none());

    // A cache that disappears later does not fail the spin-up either.
    std::fs::remove_file(tmp.path().join(".grok/models_cache.json")).unwrap();
    let gone = spin_up(
        &state,
        OWNER,
        &spin_up_body("gus", "grok", Some("grok-x"), None),
    );
    assert_eq!(gone.status, 200);
    assert!(json_of(&gone).get("context_window").is_none());
}

// ---- POST /api/v1/sessions/:id/context-window -------------------------------------------

/// Points `FL_WIRE_TMUX_BIN` at a fake tmux that reports every pane alive (or, with
/// [`FakeTmux::install_dead`], none), logs its arguments in
/// `<dir>/tmux.out` and appends what is loaded into a paste buffer to `<dir>/pasted.out`. The
/// variable is restored on drop. Hold `crate::TMUX_ENV_LOCK` while it lives.
struct FakeTmux {
    dir: std::path::PathBuf,
    prev: Option<std::ffi::OsString>,
}

impl FakeTmux {
    fn install(dir: &std::path::Path) -> Self {
        Self::install_with(dir, true)
    }

    /// A tmux whose panes and windows are all gone: every liveness check fails.
    fn install_dead(dir: &std::path::Path) -> Self {
        Self::install_with(dir, false)
    }

    fn install_with(dir: &std::path::Path, alive: bool) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let bin = dir.join("fake-tmux.sh");
        let probe = if alive { "echo \"%12\"" } else { "exit 1" };
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\necho \"$*\" >> \"{log}\"\nif [ \"$1\" = \"display-message\" ] || [ \"$1\" = \"list-panes\" ]; then\n  {probe}\nelif [ \"$1\" = \"load-buffer\" ]; then\n  cat >> \"{pasted}\"\nfi\n",
                log = dir.join("tmux.out").display(),
                pasted = dir.join("pasted.out").display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let prev = std::env::var_os("FL_WIRE_TMUX_BIN");
        // SAFETY: callers hold TMUX_ENV_LOCK; the previous value is restored on drop.
        unsafe { std::env::set_var("FL_WIRE_TMUX_BIN", &bin) };
        Self {
            dir: dir.to_path_buf(),
            prev,
        }
    }

    /// Every text pasted into a pane so far, one entry per paste.
    fn pasted(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("pasted.out"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn tmux_calls(&self) -> String {
        std::fs::read_to_string(self.dir.join("tmux.out")).unwrap_or_default()
    }
}

impl Drop for FakeTmux {
    fn drop(&mut self) {
        // SAFETY: see `install`.
        unsafe {
            match self.prev.take() {
                Some(v) => std::env::set_var("FL_WIRE_TMUX_BIN", v),
                None => std::env::remove_var("FL_WIRE_TMUX_BIN"),
            }
        }
    }
}

fn install_grok_route(tmp: &TempDir, persona: &str, session_id: &str) {
    use fl_core::at::At;
    use fl_wire::identity::{RouteTable, VendorRoute};

    let path = tmp.path().join(".cache/agent-bus/routes.json");
    let mut routes = RouteTable::load(Some(&path));
    routes.upsert(
        persona,
        VendorRoute::Grok {
            session_id: session_id.into(),
            cwd: None,
            tmux_target: Some(format!("grok:{persona}")),
            tmux_pane: Some("%12".into()),
        },
        At::from_unix_millis(1),
    );
    routes.save(Some(&path)).unwrap();
}

fn set_window(state: &HubState, token: &str, target: &str, body: &Value) -> HttpResponse {
    send(
        state,
        "POST",
        &format!("/api/v1/sessions/{target}/context-window"),
        token,
        Some(body),
    )
}

#[test]
fn a_peer_cannot_set_a_window_and_the_body_is_not_read() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    write_grok_cache(&tmp);
    let state = hub(&tmp);
    let tmux = FakeTmux::install(tmp.path());
    assert_eq!(
        spin_up(
            &state,
            OWNER,
            &spin_up_body("ada", "grok", Some("grok-x"), None)
        )
        .status,
        200
    );
    install_grok_route(&tmp, "ada", "gk-ada");
    let mut frames = state.subscribe();

    // A valid body, a malformed one and no body at all: 403 every time, never a 400.
    let url = "/api/v1/sessions/ada/context-window";
    for body in [
        Some("{\"context_window\":500000}"),
        Some("{ not json"),
        None,
    ] {
        let mut req =
            HttpRequest::new("POST", url).with_header("Authorization", format!("Bearer {PEER}"));
        if let Some(body) = body {
            req.body = body.as_bytes().to_vec();
        }
        let resp = handle_http_request(&state, &req);
        assert_eq!(resp.status, 403, "{body:?}");
    }
    // No token at all is not a Peer: 401.
    let anon = handle_http_request(
        &state,
        &HttpRequest::new("POST", url).with_json_body(&json!({ "context_window": 500_000 })),
    );
    assert_eq!(anon.status, 401);

    // Nothing was stored, sent or announced.
    assert!(record(&state, "grok:ada").get("context_window").is_none());
    assert_eq!(tmux.tmux_calls(), "");
    assert!(tmux.pasted().is_empty());
    assert!(frames.try_recv().is_err());
}

#[test]
fn an_unknown_session_is_a_404_and_a_bad_body_is_a_400() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    write_grok_cache(&tmp);
    let state = hub(&tmp);
    let tmux = FakeTmux::install(tmp.path());
    let unknown = set_window(
        &state,
        OWNER,
        "nobody",
        &json!({ "context_window": 500_000 }),
    );
    assert_eq!(unknown.status, 404, "{}", error_of(&unknown));

    assert_eq!(
        spin_up(
            &state,
            OWNER,
            &spin_up_body("ada", "grok", Some("grok-x"), None)
        )
        .status,
        200
    );
    install_grok_route(&tmp, "ada", "gk-ada");
    for bad in [
        json!({ "context_window": "500000" }),
        json!({ "context_window": "500k" }),
        json!({ "context_window": 0 }),
        json!({ "context_window": -5 }),
        json!({ "context_window": 2.5 }),
        json!({ "context_window": 500_000.0 }),
        json!({ "context_window": true }),
        json!({ "context_window": [500_000] }),
        json!({ "context_window": 1e30 }),
        json!({}),
        json!({ "window": 500_000 }),
    ] {
        let resp = set_window(&state, OWNER, "ada", &bad);
        assert_eq!(resp.status, 400, "{bad}");
        assert!(error_of(&resp).contains("context_window"), "{bad}");
    }
    let not_object = send(
        &state,
        "POST",
        "/api/v1/sessions/ada/context-window",
        OWNER,
        Some(&json!([1])),
    );
    assert_eq!(not_object.status, 400);
    // Nothing was stored or sent.
    assert!(record(&state, "grok:ada").get("context_window").is_none());
    assert!(tmux.pasted().is_empty());
}

#[test]
fn a_grok_window_is_validated_stored_sent_live_and_cleared_with_null() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    // The cache lists 256000 and 500000 for grok-x.
    write_grok_cache(&tmp);
    let state = hub(&tmp);
    let tmux = FakeTmux::install(tmp.path());
    assert_eq!(
        spin_up(
            &state,
            OWNER,
            &spin_up_body("ada", "grok", Some("grok-x"), None)
        )
        .status,
        200
    );
    install_grok_route(&tmp, "ada", "gk-ada");
    let mut frames = state.subscribe();

    let ok = set_window(&state, OWNER, "ada", &json!({ "context_window": 500_000 }));
    assert_eq!(ok.status, 200, "{}", error_of(&ok));
    assert_eq!(
        json_of(&ok),
        json!({
            "ok": true,
            "session_id": "gk-ada",
            "vendor": "grok",
            "context_window": 500_000,
            "persisted": true,
            "method": "operator-prompt",
        })
    );
    assert_eq!(tmux.pasted(), vec!["/context-window 500000"]);
    let frame = frames.try_recv().unwrap();
    assert_eq!(
        (frame.channel.as_str(), frame.event.as_str()),
        ("sessions", "session.context_window_changed")
    );
    assert_eq!(frame.data["context_window"], 500_000);
    // The stored value is on the record and in the hosted-sessions list.
    assert_eq!(record(&state, "grok:ada")["context_window"], 500_000);
    // The model's own default size is valid too (a no-op, but accepted).
    let own = set_window(
        &state,
        OWNER,
        "gk-ada",
        &json!({ "context_window": 256_000 }),
    );
    assert_eq!(own.status, 200, "{}", error_of(&own));
    assert_eq!(json_of(&own)["persisted"], true);
    assert_eq!(record(&state, "grok:ada")["context_window"], 256_000);
    assert_eq!(
        tmux.pasted(),
        vec!["/context-window 500000", "/context-window 256000"]
    );

    // A size the model does not offer is a 400 that names the sizes; the record and the CLI are
    // left as they were.
    let refused = set_window(&state, OWNER, "ada", &json!({ "context_window": 400_000 }));
    assert_eq!(refused.status, 400);
    let why = error_of(&refused);
    assert!(
        why.contains("256000, 500000") && why.contains("grok-x"),
        "{why}"
    );
    assert_eq!(record(&state, "grok:ada")["context_window"], 256_000);
    assert_eq!(tmux.pasted().len(), 2);

    // null clears the record and sends nothing.
    let cleared = set_window(&state, OWNER, "ada", &json!({ "context_window": null }));
    assert_eq!(cleared.status, 200, "{}", error_of(&cleared));
    assert_eq!(
        json_of(&cleared),
        json!({
            "ok": true,
            "session_id": "gk-ada",
            "vendor": "grok",
            "context_window": null,
            "persisted": true,
            "method": "stored",
        })
    );
    assert!(record(&state, "grok:ada").get("context_window").is_none());
    assert_eq!(tmux.pasted().len(), 2);
}

fn grok_sessions_with_colliding_names(tmp: &TempDir, zoe_model: &str) -> HubState {
    write_grok_cache(tmp);
    let state = hub(tmp);
    for (persona, model) in [("ada", "grok-y"), ("zoe", zoe_model)] {
        let spun = spin_up(
            &state,
            OWNER,
            &spin_up_body(persona, "grok", Some(model), None),
        );
        assert_eq!(spun.status, 200, "{}", error_of(&spun));
    }
    install_grok_route(tmp, "ada", "gk-ada");
    install_grok_route(tmp, "zoe", "ada");
    state
}

fn listed_model(state: &HubState, id: &str) -> Value {
    let listed = send(state, "GET", "/api/v1/sessions", OWNER, None);
    assert_eq!(listed.status, 200);
    json_of(&listed)["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id)
        .unwrap()["model"]
        .clone()
}

fn remove_zoe_route(tmp: &TempDir) {
    let path = tmp.path().join(".cache/agent-bus/routes.json");
    let mut routes = fl_wire::identity::RouteTable::load(Some(&path));
    routes.entries.remove("zoe").unwrap();
    routes.save(Some(&path)).unwrap();
}

fn assert_large_window_refused(state: &HubState) {
    let refused = set_window(
        state,
        OWNER,
        "grok:zoe",
        &json!({"context_window": 500_000}),
    );
    assert_eq!(refused.status, 400, "{}", json_of(&refused));
    assert!(error_of(&refused).contains("grok-y"));
    assert!(record(state, "grok:zoe").get("context_window").is_none());
}

#[test]
fn record_only_model_write_survives_native_route_rediscovery() {
    let tmp = TempDir::new().unwrap();
    let state = grok_sessions_with_colliding_names(&tmp, "grok-y");
    let choose = |model: &str| {
        let response = send(
            &state,
            "POST",
            "/api/v1/sessions/grok:zoe/model",
            OWNER,
            Some(&json!({"model": model})),
        );
        assert_eq!(response.status, 200, "{}", error_of(&response));
        assert_eq!(record(&state, "grok:zoe")["model"], model);
    };
    choose("grok-x");
    assert_eq!(listed_model(&state, "ada"), "grok-x");
    remove_zoe_route(&tmp);
    choose("grok-y");

    install_grok_route(&tmp, "zoe", "ada");
    assert_large_window_refused(&state);
    assert_eq!(listed_model(&state, "ada"), "grok-y");
}

#[test]
fn public_persona_model_decides_both_summary_and_window() {
    let tmp = TempDir::new().unwrap();
    let state = grok_sessions_with_colliding_names(&tmp, "grok-x");
    state.set_session_model_override(
        "zoe",
        crate::session_actions::ModelOverride::new("grok-y".into(), None),
    );
    assert_eq!(listed_model(&state, "ada"), "grok-y");
    assert_large_window_refused(&state);
    assert_eq!(record(&state, "grok:zoe")["model"], "grok-x");
    remove_zoe_route(&tmp);
    assert_large_window_refused(&state);
    assert_eq!(state.session_model_override("zoe").unwrap().model, "grok-y");
}

#[test]
fn public_persona_model_survives_route_loss_after_hub_restart() {
    let tmp = TempDir::new().unwrap();
    drop(grok_sessions_with_colliding_names(&tmp, "grok-x"));
    let state = hub(&tmp);
    state.set_session_model_override(
        "zoe",
        crate::session_actions::ModelOverride::new("grok-y".into(), None),
    );
    assert_eq!(listed_model(&state, "ada"), "grok-y");
    remove_zoe_route(&tmp);
    assert_large_window_refused(&state);
    assert_eq!(
        state.session_model_override("grok:zoe").unwrap().model,
        "grok-y"
    );
}

#[test]
fn public_persona_model_follows_grok_from_placeholder_to_native_id() {
    let tmp = TempDir::new().unwrap();
    let state = grok_sessions_with_colliding_names(&tmp, "grok-x");
    install_grok_route(&tmp, "zoe", "");
    state.set_session_model_override(
        "zoe",
        crate::session_actions::ModelOverride::new("grok-y".into(), None),
    );
    assert_eq!(listed_model(&state, "grok-zoe"), "grok-y");
    install_grok_route(&tmp, "zoe", "ada");
    assert_large_window_refused(&state);
    assert_eq!(listed_model(&state, "ada"), "grok-y");
    assert!(state.session_model_override("grok-zoe").is_none());
}

#[test]
fn clearing_a_native_model_alias_removes_only_its_hosted_choice() {
    for poll_first in [true, false] {
        let tmp = TempDir::new().unwrap();
        let state = grok_sessions_with_colliding_names(&tmp, "grok-x");
        if poll_first {
            assert_eq!(listed_model(&state, "ada"), "grok-x");
            assert_eq!(listed_model(&state, "gk-ada"), "grok-y");
            remove_zoe_route(&tmp);
        }
        state.clear_session_model_override("ada");
        assert_eq!(
            state.session_model_override("grok:ada").unwrap().model,
            "grok-y"
        );
        assert!(state.session_model_override("grok:zoe").is_none());
        state.clear_session_model_override("gk-ada");
        assert!(state.session_model_override("grok:ada").is_none());
        assert!(state.session_model_override("gk-ada").is_none());
    }
}

#[test]
fn model_cleanup_defers_an_unresolved_alias_while_the_store_is_busy() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let state = grok_sessions_with_colliding_names(&tmp, "grok-x");
    let store = state.open_store().unwrap();
    state.clear_session_model_override("ada");
    assert_eq!(
        state.session_model_override("grok:ada").unwrap().model,
        "grok-y"
    );
    assert_eq!(
        state.session_model_override("grok:zoe").unwrap().model,
        "grok-x"
    );
    drop(store);
    assert!(state.session_model_override("grok:zoe").is_none());
    assert_eq!(listed_model(&state, "gk-ada"), "grok-y");
}

#[test]
fn model_cleanup_defers_resolved_ids_only_through_the_clear_request() {
    for republish in [false, true] {
        let tmp = TempDir::new().unwrap();
        let state = grok_sessions_with_colliding_names(&tmp, "grok-y");
        let choose = |model: &str| {
            state.set_session_model_override(
                "ada",
                crate::session_actions::ModelOverride::new(model.into(), None),
            );
        };
        choose("grok-x");
        assert_eq!(listed_model(&state, "ada"), "grok-x");
        let store = state.open_store().unwrap();
        state.clear_session_model_override("ada");
        if republish {
            choose("later");
        }
        drop(store);
        if republish {
            assert_eq!(listed_model(&state, "ada"), "later");
        } else {
            assert_ne!(listed_model(&state, "ada"), "grok-x");
            assert!(state.session_model_override("grok:zoe").is_none());
        }
        assert_eq!(
            state.session_model_override("grok:ada").unwrap().model,
            "grok-y"
        );
    }
}

#[test]
fn model_cleanup_clears_a_unique_remembered_persona_after_route_loss() {
    for deferred in [false, true] {
        let tmp = TempDir::new().unwrap();
        drop(grok_sessions_with_colliding_names(&tmp, "grok-y"));
        let state = hub(&tmp);
        state.set_session_model_override("ada", ModelOverride::new("grok-x".into(), None));
        assert_eq!(listed_model(&state, "ada"), "grok-x");
        remove_zoe_route(&tmp);
        let store = deferred.then(|| state.open_store().unwrap());
        state.clear_session_model_override("zoe");
        if deferred {
            assert!(state.session_model_override("ada").is_some());
        }
        drop(store);
        assert!(state.session_model_override("ada").is_none());
        assert!(state.session_model_override("grok:zoe").is_none());
    }
}

#[test]
fn model_cleanup_honors_a_clear_during_remodel_rollback() {
    for (clear_key, replacement) in [
        ("ada", None),
        ("ada", Some("later")),
        ("zoe", Some("grok-x")),
        ("grok:zoe", None),
    ] {
        let tmp = TempDir::new().unwrap();
        drop(grok_sessions_with_colliding_names(&tmp, "grok-y"));
        let state = hub(&tmp);
        state.set_session_model_override("ada", ModelOverride::new("grok-x".into(), None));
        assert_eq!(listed_model(&state, "ada"), "grok-x");
        let writer = state.clone();
        crate::api::BEFORE_REMODEL_MODEL_RESTORE.set(Some(Box::new(move || {
            assert!(writer.session_model_override("ada").is_none());
            writer.clear_session_model_override(clear_key);
            if let Some(model) = replacement {
                writer.set_session_model_override("ada", ModelOverride::new(model.into(), None));
                // A poll can also finish before rollback returns the old choice.
                writer.with_model_overrides(Vec::new());
            }
        })));
        lifecycle::FAIL_SPIN_UP_VENDORS.set(vec!["claude".into()]);
        let response = send(
            &state,
            "POST",
            "/api/v1/sessions/grok:zoe/remodel",
            OWNER,
            Some(&json!({"vendor":"claude", "model":"sonnet"})),
        );
        lifecycle::FAIL_SPIN_UP_VENDORS.take();
        assert_eq!(response.status, 502, "{}", json_of(&response));
        assert_eq!(json_of(&response)["outcome"], "restored");
        for key in ["ada", "grok:zoe"] {
            let model = state.session_model_override(key).map(|m| m.model);
            assert_eq!(
                model.as_deref(),
                replacement,
                "cleared {clear_key}, read {key}"
            );
        }
        assert!(!state.model_overrides().has_pending_clears());
    }
}

#[test]
fn model_cleanup_remembers_exact_only_ownership_after_hub_restart() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for (action, body) in [
        ("decommission", json!({"mode": "teardown"})),
        ("remodel", json!({"vendor": "claude", "model": "sonnet"})),
    ] {
        let tmp = TempDir::new().unwrap();
        drop(grok_sessions_with_colliding_names(&tmp, "grok-y"));
        let state = hub(&tmp);
        state.set_session_model_override(
            "ada",
            crate::session_actions::ModelOverride::new("grok-x".into(), None),
        );
        assert_eq!(listed_model(&state, "ada"), "grok-x");
        remove_zoe_route(&tmp);
        let response = send(
            &state,
            "POST",
            &format!("/api/v1/sessions/grok:zoe/{action}"),
            OWNER,
            Some(&body),
        );
        assert_eq!(response.status, 200, "{}", json_of(&response));
        assert!(state.session_model_override("ada").is_none(), "{action}");
    }
}

#[test]
fn model_cleanup_forgets_exact_only_ownership_on_rebind() {
    let tmp = TempDir::new().unwrap();
    drop(grok_sessions_with_colliding_names(&tmp, "grok-y"));
    let state = hub(&tmp);
    state.set_session_model_override(
        "ada",
        crate::session_actions::ModelOverride::new("grok-x".into(), None),
    );
    assert_eq!(listed_model(&state, "ada"), "grok-x");
    install_grok_route(&tmp, "ada", "ada");
    assert_eq!(listed_model(&state, "ada"), "grok-x");
    // Force teardown to use remembered ownership, with no saved route
    // left to warn it that the ID now belongs to another session.
    std::fs::remove_file(tmp.path().join(".cache/agent-bus/routes.json")).unwrap();
    assert!(state.session_model_override("grok:zoe").is_none());
    let response = send(
        &state,
        "POST",
        "/api/v1/sessions/grok:zoe/decommission",
        OWNER,
        Some(&json!({"mode": "teardown"})),
    );
    assert_eq!(response.status, 200, "{}", json_of(&response));
    assert_eq!(state.session_model_override("ada").unwrap().model, "grok-x");
    assert_eq!(
        state.session_model_override("grok:ada").unwrap().model,
        "grok-x"
    );
}

#[test]
fn model_cleanup_takes_the_remembered_exact_choice_after_route_loss() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for (action, body) in [
        ("decommission", json!({"mode": "teardown"})),
        ("remodel", json!({"vendor": "claude", "model": "sonnet"})),
    ] {
        let tmp = TempDir::new().unwrap();
        let state = grok_sessions_with_colliding_names(&tmp, "grok-y");
        state.set_session_model_override(
            "ada",
            crate::session_actions::ModelOverride::new("grok-x".into(), None),
        );
        assert_eq!(listed_model(&state, "ada"), "grok-x");
        remove_zoe_route(&tmp);
        let response = send(
            &state,
            "POST",
            &format!("/api/v1/sessions/grok:zoe/{action}"),
            OWNER,
            Some(&body),
        );
        assert_eq!(response.status, 200, "{}", json_of(&response));
        assert!(state.session_model_override("grok:zoe").is_none());
        // With Zoe's exact ID gone, only Ada's persona matches this spelling.
        assert_eq!(
            state.session_model_override("ada").unwrap().model,
            "grok-y",
            "{action}"
        );
    }
}

#[test]
fn hosted_cleanup_preserves_a_different_owners_exact_model_on_the_queue_alias() {
    for (action, body) in [
        ("decommission", json!({"mode": "teardown"})),
        ("remodel", json!({"vendor": "claude", "model": "sonnet"})),
    ] {
        for poll_first in [false, true] {
            let tmp = TempDir::new().unwrap();
            let state = grok_sessions_with_colliding_names(&tmp, "grok-y");
            state.set_session_model_override(
                "ada",
                crate::session_actions::ModelOverride::new("grok-x".into(), None),
            );
            if poll_first {
                assert_eq!(listed_model(&state, "ada"), "grok-x");
            }
            let response = send(
                &state,
                "POST",
                &format!("/api/v1/sessions/grok:ada/{action}"),
                OWNER,
                Some(&body),
            );
            assert_eq!(response.status, 200, "{}", json_of(&response));
            assert!(state.session_model_override("grok:ada").is_none());
            assert_eq!(listed_model(&state, "ada"), "grok-x", "{action}");
            assert_eq!(
                state.session_model_override("grok:zoe").unwrap().model,
                "grok-x"
            );
        }
    }
}

#[test]
fn reassigned_native_model_does_not_follow_its_former_owner() {
    let tmp = TempDir::new().unwrap();
    let state = grok_sessions_with_colliding_names(&tmp, "grok-y");
    assert_eq!(listed_model(&state, "gk-ada"), "grok-y");
    install_grok_route(&tmp, "zoe", "gk-ada");
    state.set_session_model_override(
        "gk-ada",
        crate::session_actions::ModelOverride::new("grok-x".into(), None),
    );
    assert_eq!(listed_model(&state, "gk-ada"), "grok-x");
    assert_eq!(
        state.session_model_override("grok:ada").unwrap().model,
        "grok-y"
    );
    state.clear_session_model_override("grok:ada");
    assert_eq!(listed_model(&state, "gk-ada"), "grok-x");
}

fn duplicate_zoes_saved_route(tmp: &TempDir) {
    // Normal upsert transfers the ID. Seed a legacy file where Ada sorts
    // first, Eve is newest but unregistered, and Zoe is newest among residents.
    install_grok_route(tmp, "eve", "gk-eve");
    let path = tmp.path().join(".cache/agent-bus/routes.json");
    let mut routes = fl_wire::identity::RouteTable::load(Some(&path));
    routes.entries.get_mut("ada").unwrap().route = routes.entries["zoe"].route.clone();
    routes.entries.get_mut("eve").unwrap().route = routes.entries["zoe"].route.clone();
    routes.entries.get_mut("zoe").unwrap().updated_at = fl_core::at::At::from_unix_millis(2);
    routes.entries.get_mut("eve").unwrap().updated_at = fl_core::at::At::from_unix_millis(3);
    routes.save(Some(&path)).unwrap();
}

#[test]
fn duplicate_saved_native_claims_clear_the_owner_selected_by_discovery() {
    let tmp = TempDir::new().unwrap();
    let state = grok_sessions_with_colliding_names(&tmp, "grok-x");
    duplicate_zoes_saved_route(&tmp);
    assert_eq!(listed_model(&state, "ada"), "grok-x");
    state.clear_session_model_override("ada");
    assert!(state.session_model_override("grok:zoe").is_none());
    assert_eq!(
        state.session_model_override("grok:ada").unwrap().model,
        "grok-y"
    );
}

#[test]
fn model_less_spin_up_clears_a_concurrent_webhook_persona_choice() {
    use fl_wire::identity::{RouteTable, VendorRoute};

    let tmp = TempDir::new().unwrap();
    let state = hub(&tmp);
    let path = tmp.path().join(".cache/agent-bus/routes.json");
    let mut routes = RouteTable::default();
    routes.upsert(
        "ada",
        VendorRoute::Webhook {
            socket_path: tmp.path().join("ada.sock"),
        },
        fl_core::at::At::from_unix_millis(1),
    );
    routes.save(Some(&path)).unwrap();
    let writer = state.clone();
    crate::api::BEFORE_SPIN_UP_MODEL_PUBLISH.set(Some(Box::new(move || {
        std::thread::spawn(move || {
            writer.set_session_model_override("ada", ModelOverride::new("old".into(), None));
        })
        .join()
        .unwrap();
    })));
    let spun = spin_up(&state, OWNER, &spin_up_body("ada", "grok", None, None));
    assert_eq!(spun.status, 200, "{}", error_of(&spun));
    assert!(state.session_model_override("webhook-ada").is_none());
    assert!(state.session_model_override("ada").is_none());
}

#[test]
fn model_less_spin_up_supersedes_pending_persona_on_an_existing_route() {
    let tmp = TempDir::new().unwrap();
    let state = hub(&tmp);
    install_grok_route(&tmp, "ada", "gk-ada");
    state.set_session_model_override(
        "ada",
        crate::session_actions::ModelOverride::new("grok-x".into(), None),
    );
    let spun = spin_up(&state, OWNER, &spin_up_body("ada", "grok", None, None));
    assert_eq!(spun.status, 200, "{}", error_of(&spun));
    assert!(state.session_model_override("gk-ada").is_none());
    assert_ne!(listed_model(&state, "gk-ada"), "grok-x");
}

#[test]
fn spin_up_supersedes_a_pending_persona_model() {
    let tmp = TempDir::new().unwrap();
    let state = hub(&tmp);
    state.set_session_model_override(
        "ada",
        crate::session_actions::ModelOverride::new("grok-x".into(), None),
    );
    let spun = spin_up(
        &state,
        OWNER,
        &spin_up_body("ada", "grok", Some("grok-y"), None),
    );
    assert_eq!(spun.status, 200, "{}", error_of(&spun));
    install_grok_route(&tmp, "ada", "gk-ada");
    assert_eq!(listed_model(&state, "gk-ada"), "grok-y");
}

fn install_passive_zoe_session(tmp: &TempDir) {
    let sessions = tmp.path().join(".claude/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join("4242.json"),
        json!({"name":"zoe","sessionId":"ada","messagingSocketPath":tmp.path().join("zoe.sock")})
            .to_string(),
    )
    .unwrap();
}

#[test]
fn spin_up_model_cleanup_preserves_a_concurrent_passive_native_choice() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let state = hub(&tmp);
    install_passive_zoe_session(&tmp);
    let writer = state.clone();
    crate::api::BEFORE_SPIN_UP_MODEL_PUBLISH.set(Some(Box::new(move || {
        std::thread::spawn(move || {
            writer.set_session_model_override(
                "ada",
                crate::session_actions::ModelOverride::new("sonnet".into(), None),
            );
        })
        .join()
        .unwrap();
    })));
    let spun = spin_up(
        &state,
        OWNER,
        &spin_up_body("ada", "grok", Some("grok-y"), None),
    );
    assert_eq!(spun.status, 200, "{}", error_of(&spun));
    assert_eq!(listed_model(&state, "ada"), "sonnet");
    assert_eq!(
        state.session_model_override("grok:ada").unwrap().model,
        "grok-y"
    );
}

#[test]
fn spin_up_model_cleanup_preserves_a_pending_passive_native_id() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let state = hub(&tmp);
    install_passive_zoe_session(&tmp);
    state.set_session_model_override(
        "ada",
        crate::session_actions::ModelOverride::new("sonnet".into(), None),
    );
    let spun = spin_up(
        &state,
        OWNER,
        &spin_up_body("ada", "grok", Some("grok-y"), None),
    );
    assert_eq!(spun.status, 200, "{}", error_of(&spun));
    assert_eq!(listed_model(&state, "ada"), "sonnet");
    assert_eq!(
        state.session_model_override("grok:ada").unwrap().model,
        "grok-y"
    );
}

fn projects_with_ada_and_zoe(tmp: &TempDir) -> HubState {
    write_grok_cache(tmp);
    let state = hub(tmp);
    for (persona, project) in [("ada", "alpha"), ("zoe", "beta")] {
        let created = send(
            &state,
            "POST",
            "/api/v1/projects",
            OWNER,
            Some(&json!({"kind":"virtual", "name":project})),
        );
        assert_eq!(created.status, 201, "{}", json_of(&created));
        let mut body = spin_up_body(persona, "grok", Some("grok-y"), None);
        body["project"] = json!(project);
        let spun = spin_up(&state, OWNER, &body);
        assert_eq!(spun.status, 200, "{}", error_of(&spun));
    }
    install_grok_route(tmp, "ada", "gk-ada");
    state
}

fn delete_alpha(state: &HubState) -> HttpResponse {
    send(
        state,
        "DELETE",
        "/api/v1/projects/alpha",
        OWNER,
        Some(&json!({"decommission_agents":true})),
    )
}

fn assert_zoe_survives_project_deletion(state: &HubState, zoe_model: &str) {
    let deleted = delete_alpha(state);
    assert_eq!(deleted.status, 200, "{}", json_of(&deleted));
    assert_eq!(json_of(&deleted)["decommissioned_agents"], 1);
    assert!(state.session_model_override("grok:ada").is_none());
    assert_eq!(
        state.session_model_override("ada").unwrap().model,
        zoe_model
    );
    assert_zoe_listed(state, zoe_model);
}

fn assert_zoe_listed(state: &HubState, zoe_model: &str) {
    let listed = send(state, "GET", "/api/v1/sessions", OWNER, None);
    assert_eq!(listed.status, 200);
    let body = json_of(&listed);
    let sessions = body["sessions"].as_array().unwrap();
    assert!(!sessions.iter().any(|s| s["id"] == "gk-ada"));
    assert!(
        sessions
            .iter()
            .any(|s| s["id"] == "ada" && s["persona"] == "zoe" && s["model"] == zoe_model),
        "{body}"
    );
}

#[test]
fn project_model_cleanup_preserves_another_projects_native_id() {
    for poll_first in [false, true] {
        let tmp = TempDir::new().unwrap();
        let state = projects_with_ada_and_zoe(&tmp);
        install_grok_route(&tmp, "zoe", "ada");
        state.set_session_model_override("ada", ModelOverride::new("grok-x".into(), None));
        if poll_first {
            assert_eq!(listed_model(&state, "ada"), "grok-x");
        }
        assert_zoe_survives_project_deletion(&state, "grok-x");
        assert_eq!(
            state.session_model_override("grok:zoe").unwrap().model,
            "grok-x"
        );
    }
}

#[test]
fn project_model_cleanup_preserves_a_passive_native_choice() {
    let tmp = TempDir::new().unwrap();
    let state = projects_with_ada_and_zoe(&tmp);
    install_passive_zoe_session(&tmp);
    state.set_session_model_override("ada", ModelOverride::new("sonnet".into(), None));
    assert_zoe_survives_project_deletion(&state, "sonnet");
}

#[test]
fn project_model_cleanup_preserves_a_passive_id_despite_a_stale_saved_route() {
    let tmp = TempDir::new().unwrap();
    let state = projects_with_ada_and_zoe(&tmp);
    install_grok_route(&tmp, "zoe", "gk-old-zoe");
    install_passive_zoe_session(&tmp);
    // No list request has bound the public key before Ada's teardown.
    state.set_session_model_override("ada", ModelOverride::new("sonnet".into(), None));
    assert_zoe_survives_project_deletion(&state, "sonnet");
}

#[test]
fn project_model_cleanup_refuses_a_losing_duplicate_before_any_teardown() {
    let tmp = TempDir::new().unwrap();
    let state = projects_with_ada_and_zoe(&tmp);
    // An earlier member must survive even if the conflicting member is last.
    let mut body = spin_up_body("aaron", "grok", Some("grok-y"), None);
    body["project"] = json!("alpha");
    let spun = spin_up(&state, OWNER, &body);
    assert_eq!(spun.status, 200, "{}", error_of(&spun));
    install_grok_route(&tmp, "zoe", "ada");
    duplicate_zoes_saved_route(&tmp);
    state.set_session_model_override("ada", ModelOverride::new("grok-x".into(), None));
    let get = |path| {
        let response = send(&state, "GET", path, OWNER, None);
        assert_eq!(response.status, 200, "{}", json_of(&response));
        json_of(&response)
    };
    let projects = get("/api/v1/projects");
    let hosted = get("/api/v1/hosted-sessions");
    let route_path = tmp.path().join(".cache/agent-bus/routes.json");
    let routes = std::fs::read(&route_path).unwrap();
    let deleted = delete_alpha(&state);
    assert_eq!(deleted.status, 409, "{}", json_of(&deleted));
    let error = error_of(&deleted);
    assert!(error.contains("ada") && error.contains("zoe"), "{error}");
    assert_eq!(get("/api/v1/projects"), projects);
    assert_eq!(get("/api/v1/hosted-sessions"), hosted);
    assert_eq!(std::fs::read(route_path).unwrap(), routes);
    assert_eq!(
        state.session_model_override("grok:ada").unwrap().model,
        "grok-y"
    );
    assert_zoe_listed(&state, "grok-x");

    // Repair only Ada's claim. The duplicate between Zoe and Eve is unrelated.
    install_grok_route(&tmp, "ada", "gk-ada");
    let retry = delete_alpha(&state);
    assert_eq!(retry.status, 200, "{}", json_of(&retry));
    assert_eq!(json_of(&retry)["decommissioned_agents"], 2);
    assert_zoe_listed(&state, "grok-x");
}

#[test]
fn project_model_cleanup_refuses_a_scan_that_transfers_a_legacy_claim_after_preflight() {
    use crate::discovery::{TEST_LEGACY_ROUTES, save_route_scan};
    use fl_core::at::At;
    use std::time::Instant;

    let tmp = TempDir::new().unwrap();
    let mut state = projects_with_ada_and_zoe(&tmp);
    install_grok_route(&tmp, "ada", "ada");
    let legacy = state.route_files().primary();
    let original = std::fs::read(&legacy).unwrap();
    state.wire_routes_path = Some(tmp.path().join("primary.json"));
    std::fs::write(state.route_files().primary(), &original).unwrap();
    TEST_LEGACY_ROUTES.set(Some(legacy.clone()));
    let projects = || json_of(&send(&state, "GET", "/api/v1/projects", OWNER, None));
    let before = projects();
    let hosted = record(&state, "grok:ada");
    let (queued, _) = state.enqueue_session_prompt(
        "grok:ada",
        Some("ada".into()),
        "keep".into(),
        "keep".into(),
        "owner".into(),
        vec![],
    );

    // Both files agree at preflight. The scan transfers only the primary
    // registration while deletion still holds Ada's lifecycle fence.
    let writer = state.clone();
    lifecycle::TEST_BEFORE_EDIT_SAVED_ROUTES.set(Some(Box::new(move || {
        std::thread::spawn(move || {
            let files = writer.route_files();
            let base = files.load();
            let mut scan = base.clone();
            scan.upsert(
                "zoe",
                base.entries["ada"].route.clone(),
                At::from_unix_millis(2),
            );
            let saved = save_route_scan(files, &base, &scan, Instant::now());
            assert!(saved.get("ada").is_none() && saved.get("zoe").is_some());
            writer.set_session_model_override("ada", ModelOverride::new("grok-x".into(), None));
        })
        .join()
        .unwrap();
    })));
    let deleted = delete_alpha(&state);
    TEST_LEGACY_ROUTES.take();
    assert_eq!(deleted.status, 409, "{}", json_of(&deleted));
    let error = error_of(&deleted);
    assert!(error.contains("ada") && error.contains("zoe"), "{error}");
    assert_eq!(std::fs::read(legacy).unwrap(), original);
    assert_eq!(projects(), before);
    assert_eq!(record(&state, "grok:ada"), hosted);
    assert_eq!(state.session_queue("grok:ada"), [queued]);
    assert_eq!(
        state.session_model_override("grok:ada").unwrap().model,
        "grok-y"
    );
    assert_zoe_listed(&state, "grok-x");
}

#[test]
fn project_model_cleanup_preserves_a_concurrent_native_choice_after_restart() {
    for passive in [false, true] {
        let tmp = TempDir::new().unwrap();
        drop(projects_with_ada_and_zoe(&tmp));
        let state = hub(&tmp);
        if passive {
            install_passive_zoe_session(&tmp);
        } else {
            install_grok_route(&tmp, "zoe", "ada");
        }
        let writer = state.clone();
        crate::project_delete::hooks::HOOKS.with_borrow_mut(|hooks| {
            hooks.before_membership_effects = Some(Box::new(move |_| {
                writer.set_session_model_override("ada", ModelOverride::new("later".into(), None));
            }));
        });
        assert_zoe_survives_project_deletion(&state, "later");
    }
}

#[test]
fn spin_up_preserves_a_pending_exact_id_on_another_route() {
    let tmp = TempDir::new().unwrap();
    let state = grok_sessions_with_colliding_names(&tmp, "grok-y");
    state.set_session_model_override(
        "ada",
        crate::session_actions::ModelOverride::new("grok-x".into(), None),
    );
    // No intervening GET has bound the public key to Zoe's native ID.
    let spun = spin_up(
        &state,
        OWNER,
        &spin_up_body("ada", "grok", Some("grok-y"), None),
    );
    assert_eq!(spun.status, 200, "{}", error_of(&spun));
    assert_eq!(listed_model(&state, "ada"), "grok-x");
    assert_eq!(listed_model(&state, "gk-ada"), "grok-y");
}

#[test]
fn colliding_native_id_keeps_the_window_on_the_selected_personas_record() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let tmux = FakeTmux::install(tmp.path());
    let state = grok_sessions_with_colliding_names(&tmp, "grok-x");

    let response = set_window(&state, OWNER, "ZOE", &json!({"context_window": 256_000}));
    assert_eq!(response.status, 200, "{}", error_of(&response));
    assert_eq!(json_of(&response)["session_id"], "ada");
    assert_eq!(json_of(&response)["persisted"], true);
    assert_eq!(tmux.pasted(), ["/context-window 256000"]);
    assert_eq!(record(&state, "grok:zoe")["context_window"], 256_000);
    assert!(record(&state, "grok:ada").get("context_window").is_none());

    // Only Zoe's model offers this size. Her native ID also wins over Ada's persona.
    let larger = set_window(&state, OWNER, "ada", &json!({"context_window": 500_000}));
    assert_eq!(larger.status, 200, "{}", error_of(&larger));
    assert_eq!(record(&state, "grok:zoe")["context_window"], 500_000);
    assert!(record(&state, "grok:ada").get("context_window").is_none());
}

#[test]
fn qualified_and_native_windows_use_the_same_latest_model() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let tmux = FakeTmux::install(tmp.path());
    let state = grok_sessions_with_colliding_names(&tmp, "grok-x");
    let choose = |target: &str, model: &str| {
        let response = send(
            &state,
            "POST",
            &format!("/api/v1/sessions/{target}/model"),
            OWNER,
            Some(&json!({"model": model})),
        );
        assert_eq!(response.status, 200, "{}", error_of(&response));
        assert_eq!(json_of(&response)["record_id"], "grok:zoe");
        assert_eq!(record(&state, "grok:zoe")["model"], model);
    };
    let large = |target| set_window(&state, OWNER, target, &json!({"context_window": 500_000}));

    // Zoe's native ID is Ada's persona. Neither alias may use Zoe's old spin-up model.
    choose("ada", "grok-y");
    for target in ["ada", "grok:zoe"] {
        let refused = large(target);
        assert_eq!(refused.status, 400, "{target}: {}", json_of(&refused));
        assert!(error_of(&refused).contains("grok-y"));
    }
    assert!(tmux.pasted().is_empty());
    assert!(record(&state, "grok:zoe").get("context_window").is_none());

    // The saved choice still applies when discovery loses Zoe's route.
    remove_zoe_route(&tmp);
    let refused = large("grok:zoe");
    assert_eq!(refused.status, 400);
    assert!(error_of(&refused).contains("grok-y"));
    install_grok_route(&tmp, "zoe", "ada");

    // Resolving the current model does not add live delivery to a record-only request.
    let stored = set_window(
        &state,
        OWNER,
        "grok:zoe",
        &json!({"context_window": 256_000}),
    );
    assert_eq!(stored.status, 200, "{}", error_of(&stored));
    assert_eq!(json_of(&stored)["method"], "stored");
    assert!(tmux.pasted().is_empty());

    // A later choice through the qualified alias also reaches the native session.
    choose("grok:zoe", "grok-x");
    let accepted = large("ada");
    assert_eq!(accepted.status, 200, "{}", error_of(&accepted));
    assert_eq!(record(&state, "grok:zoe")["context_window"], 500_000);
    assert!(record(&state, "grok:ada").get("context_window").is_none());

    write_grok_session(&tmp, "ada", Some("grok-y"));
    let refused = large("grok:zoe");
    assert_eq!(refused.status, 400);
    assert!(error_of(&refused).contains("grok-y"));
}

#[test]
fn colliding_native_id_keeps_the_model_on_the_selected_summary() {
    let tmp = TempDir::new().unwrap();
    let state = grok_sessions_with_colliding_names(&tmp, "grok-y");
    let response = send(
        &state,
        "POST",
        "/api/v1/sessions/ZOE/model",
        OWNER,
        Some(&json!({"model": "grok-x", "thinking_level": "high"})),
    );
    assert_eq!(response.status, 200, "{}", error_of(&response));
    assert_eq!(json_of(&response)["record_id"], "grok:zoe");
    assert_eq!(record(&state, "grok:zoe")["model"], "grok-x");
    assert_eq!(record(&state, "grok:ada")["model"], "grok-y");
    assert_eq!(state.session_model_override("ada").unwrap().model, "grok-x");

    let check_summaries = || {
        let listed = send(&state, "GET", "/api/v1/sessions", OWNER, None);
        assert_eq!(listed.status, 200);
        let data = json_of(&listed);
        let sessions = data["sessions"].as_array().unwrap();
        let summary = |id: &str| sessions.iter().find(|s| s["id"] == id).unwrap();
        assert_eq!(summary("ada")["model"], "grok-x");
        assert_eq!(summary("ada")["thinking_level"], "high");
        assert_eq!(summary("gk-ada")["model"], "grok-y");
        assert!(summary("gk-ada")["thinking_level"].is_null());
    };
    check_summaries();
    // Replacing Ada's persona override must leave Zoe's exact ID choice alone.
    let spun = spin_up(
        &state,
        OWNER,
        &spin_up_body("ada", "grok", Some("grok-y"), None),
    );
    assert_eq!(spun.status, 200, "{}", error_of(&spun));
    check_summaries();
}

#[test]
fn the_model_comes_from_the_operators_choice_before_the_record() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    write_grok_cache(&tmp);
    let state = hub(&tmp);
    let tmux = FakeTmux::install(tmp.path());
    // grok-y offers only 256000; the record says grok-x, which also offers 500000.
    assert_eq!(
        spin_up(
            &state,
            OWNER,
            &spin_up_body("ada", "grok", Some("grok-x"), None)
        )
        .status,
        200
    );
    install_grok_route(&tmp, "ada", "gk-ada");
    state.set_session_model_override(
        "gk-ada",
        crate::session_actions::ModelOverride::new("grok-y".into(), None),
    );
    let refused = set_window(&state, OWNER, "ada", &json!({ "context_window": 500_000 }));
    assert_eq!(refused.status, 400);
    assert!(
        error_of(&refused).contains("grok-y"),
        "{}",
        error_of(&refused)
    );
    assert!(tmux.pasted().is_empty());
}

#[test]
fn without_a_hosted_record_nothing_is_persisted_and_the_live_apply_is_all_there_is() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    write_grok_cache(&tmp);
    let state = hub(&tmp);
    let tmux = FakeTmux::install(tmp.path());
    install_grok_route(&tmp, "bob", "gk-bob");
    // No record and no known model: the sizes cannot be checked.
    let unknown_model = set_window(&state, OWNER, "bob", &json!({ "context_window": 500_000 }));
    assert_eq!(unknown_model.status, 400);
    assert!(
        error_of(&unknown_model).contains("not available"),
        "{}",
        error_of(&unknown_model)
    );
    assert!(tmux.pasted().is_empty());

    state.set_session_model_override(
        "gk-bob",
        crate::session_actions::ModelOverride::new("grok-x".into(), None),
    );
    let ok = set_window(&state, OWNER, "bob", &json!({ "context_window": 500_000 }));
    assert_eq!(ok.status, 200, "{}", error_of(&ok));
    assert_eq!(
        json_of(&ok),
        json!({
            "ok": true,
            "session_id": "gk-bob",
            "vendor": "grok",
            "context_window": 500_000,
            "persisted": false,
            "method": "operator-prompt",
        })
    );
    assert_eq!(tmux.pasted(), vec!["/context-window 500000"]);
    assert!(
        lifecycle::list_hosted_sessions(&*state.open_store().unwrap())
            .unwrap()
            .is_empty()
    );
    // Clearing a session with no record changes nothing and sends nothing.
    let cleared = set_window(&state, OWNER, "bob", &json!({ "context_window": null }));
    assert_eq!(cleared.status, 200);
    assert_eq!(json_of(&cleared)["persisted"], false);
    assert_eq!(json_of(&cleared)["method"], "stored");
    assert_eq!(tmux.pasted().len(), 1);
}

/// A fake `grok` that leaves a marker file when it runs, and the marker's path.
fn marker_grok(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let marker = dir.join("grok-ran");
    let bin = dir.join("marker-grok.sh");
    std::fs::write(&bin, format!("#!/bin/sh\ntouch \"{}\"\n", marker.display())).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, marker)
}

/// Sets `FL_WIRE_GROK_BIN` for a test and restores it on drop. Hold `TMUX_ENV_LOCK`.
struct GrokBin(Option<std::ffi::OsString>);

impl GrokBin {
    fn set(bin: &std::path::Path) -> Self {
        let prev = std::env::var_os("FL_WIRE_GROK_BIN");
        // SAFETY: callers hold TMUX_ENV_LOCK; the previous value is restored on drop.
        unsafe { std::env::set_var("FL_WIRE_GROK_BIN", bin) };
        Self(prev)
    }
}

impl Drop for GrokBin {
    fn drop(&mut self) {
        // SAFETY: see `set`.
        unsafe {
            match self.0.take() {
                Some(v) => std::env::set_var("FL_WIRE_GROK_BIN", v),
                None => std::env::remove_var("FL_WIRE_GROK_BIN"),
            }
        }
    }
}

#[test]
fn a_dead_pane_never_runs_grok_headless_and_the_window_is_only_stored() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    write_grok_cache(&tmp);
    let state = hub(&tmp);
    let tmux = FakeTmux::install_dead(tmp.path());
    let (grok, marker) = marker_grok(tmp.path());
    let _grok = GrokBin::set(&grok);
    assert_eq!(
        spin_up(
            &state,
            OWNER,
            &spin_up_body("ada", "grok", Some("grok-x"), None)
        )
        .status,
        200
    );
    install_grok_route(&tmp, "ada", "gk-ada");

    let resp = set_window(&state, OWNER, "ada", &json!({ "context_window": 500_000 }));
    assert_eq!(resp.status, 200, "{}", error_of(&resp));
    let body = json_of(&resp);
    assert_eq!(body["method"], "stored");
    assert_eq!(body["persisted"], true);
    assert_eq!(record(&state, "grok:ada")["context_window"], 500_000);
    assert!(tmux.pasted().is_empty());
    assert!(!marker.exists(), "grok ran headless");

    // Without a record there is nothing to store on and nothing sent: a 409, still no headless.
    install_grok_route(&tmp, "bob", "gk-bob");
    state.set_session_model_override(
        "gk-bob",
        crate::session_actions::ModelOverride::new("grok-x".into(), None),
    );
    let none = set_window(&state, OWNER, "bob", &json!({ "context_window": 500_000 }));
    assert_eq!(none.status, 409);
    assert_eq!(
        error_of(&none),
        "the context window was not applied: the session has no hosted record to keep it on and its Grok pane is not live"
    );
    assert!(tmux.pasted().is_empty());
    assert!(!marker.exists(), "grok ran headless");
}

#[test]
fn a_live_pane_is_pasted_and_never_runs_grok_headless() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    write_grok_cache(&tmp);
    let state = hub(&tmp);
    let tmux = FakeTmux::install(tmp.path());
    let (grok, marker) = marker_grok(tmp.path());
    let _grok = GrokBin::set(&grok);
    assert_eq!(
        spin_up(
            &state,
            OWNER,
            &spin_up_body("ada", "grok", Some("grok-x"), None)
        )
        .status,
        200
    );
    install_grok_route(&tmp, "ada", "gk-ada");
    let resp = set_window(&state, OWNER, "ada", &json!({ "context_window": 500_000 }));
    assert_eq!(resp.status, 200, "{}", error_of(&resp));
    assert_eq!(json_of(&resp)["method"], "operator-prompt");
    assert_eq!(tmux.pasted(), vec!["/context-window 500000"]);
    assert!(!marker.exists());
}

#[test]
fn the_not_applied_text_says_which_case_it_is() {
    assert_eq!(
        crate::api::context_window_not_applied(false),
        "the context window was not applied: the session has no hosted record to keep it on and its Grok pane is not live"
    );
    assert_eq!(
        crate::api::context_window_not_applied(true),
        "the context window was not applied: writing it to the session's hosted record failed and its Grok pane is not live"
    );
}

/// A Grok session on disk under `<home>/.grok/sessions/p/<id>/`, with a summary naming `model`
/// when given (what the CLI writes once the session has a model of its own).
fn write_grok_session(tmp: &TempDir, session_id: &str, model: Option<&str>) {
    let dir = tmp.path().join(".grok/sessions/p").join(session_id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("chat_history.jsonl"), "").unwrap();
    if let Some(model) = model {
        std::fs::write(
            dir.join("summary.json"),
            json!({ "current_model_id": model }).to_string(),
        )
        .unwrap();
    }
}

#[test]
fn the_sessions_own_live_model_decides_before_the_override_and_the_record() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    write_grok_cache(&tmp);
    let state = hub(&tmp);
    let tmux = FakeTmux::install(tmp.path());
    // ada: the record (and an override) say grok-x (256000, 500000); the CLI now runs grok-y.
    assert_eq!(
        spin_up(
            &state,
            OWNER,
            &spin_up_body("ada", "grok", Some("grok-x"), None)
        )
        .status,
        200
    );
    install_grok_route(&tmp, "ada", "gk-ada");
    write_grok_session(&tmp, "gk-ada", Some("grok-y"));
    state.set_session_model_override(
        "gk-ada",
        crate::session_actions::ModelOverride::new("grok-x".into(), None),
    );
    let refused = set_window(&state, OWNER, "ada", &json!({ "context_window": 500_000 }));
    assert_eq!(refused.status, 400);
    assert!(
        error_of(&refused).contains("grok-y"),
        "{}",
        error_of(&refused)
    );
    assert!(tmux.pasted().is_empty());
    assert!(record(&state, "grok:ada").get("context_window").is_none());
    let ok = set_window(&state, OWNER, "ada", &json!({ "context_window": 256_000 }));
    assert_eq!(ok.status, 200, "{}", error_of(&ok));

    // cy: the record says grok-y (256000 only); the CLI runs grok-x, which offers 500000.
    assert_eq!(
        spin_up(
            &state,
            OWNER,
            &spin_up_body("cy", "grok", Some("grok-y"), None)
        )
        .status,
        200
    );
    install_grok_route(&tmp, "cy", "gk-cy");
    write_grok_session(&tmp, "gk-cy", Some("grok-x"));
    let ok = set_window(&state, OWNER, "cy", &json!({ "context_window": 500_000 }));
    assert_eq!(ok.status, 200, "{}", error_of(&ok));
    assert_eq!(record(&state, "grok:cy")["context_window"], 500_000);
}

#[test]
fn a_config_default_model_is_no_live_report_and_falls_to_the_override_then_the_record() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    write_grok_cache(&tmp);
    // The session has a transcript but no summary, so only the config default (grok-y) is
    // readable, flagged as a default.
    std::fs::write(
        tmp.path().join(".grok/config.toml"),
        "[models]\ndefault = \"grok-y\"\n",
    )
    .unwrap();
    let state = hub(&tmp);
    let _tmux = FakeTmux::install(tmp.path());
    assert_eq!(
        spin_up(
            &state,
            OWNER,
            &spin_up_body("ada", "grok", Some("grok-x"), None)
        )
        .status,
        200
    );
    install_grok_route(&tmp, "ada", "gk-ada");
    write_grok_session(&tmp, "gk-ada", None);

    // The record's grok-x decides (500000 is on offer), not the default grok-y.
    let ok = set_window(&state, OWNER, "ada", &json!({ "context_window": 500_000 }));
    assert_eq!(ok.status, 200, "{}", error_of(&ok));

    // An override beats the record when there is no live model.
    state.set_session_model_override(
        "gk-ada",
        crate::session_actions::ModelOverride::new("grok-y".into(), None),
    );
    let refused = set_window(&state, OWNER, "ada", &json!({ "context_window": 500_000 }));
    assert_eq!(refused.status, 400);
    assert!(error_of(&refused).contains("grok-y"));

    // No record and no override: only the default is readable, and it is not used.
    install_grok_route(&tmp, "bob", "gk-bob");
    write_grok_session(&tmp, "gk-bob", None);
    let none = set_window(&state, OWNER, "bob", &json!({ "context_window": 500_000 }));
    assert_eq!(none.status, 400);
    assert!(
        error_of(&none).contains("name a model"),
        "{}",
        error_of(&none)
    );
}

#[test]
fn a_record_of_another_vendor_or_a_decommissioned_one_is_not_used() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    write_grok_cache(&tmp);
    let state = hub(&tmp);
    let tmux = FakeTmux::install(tmp.path());

    // gus has a live Claude record and a Grok route: the record's model is not grok's.
    assert_eq!(
        spin_up(
            &state,
            OWNER,
            &spin_up_body("gus", "claude", Some("opus[1m]"), None)
        )
        .status,
        200
    );
    install_grok_route(&tmp, "gus", "gk-gus");
    let unnamed = set_window(&state, OWNER, "gus", &json!({ "context_window": 500_000 }));
    assert_eq!(unnamed.status, 400);
    assert!(
        error_of(&unnamed).contains("name a model"),
        "{}",
        error_of(&unnamed)
    );
    state.set_session_model_override(
        "gk-gus",
        crate::session_actions::ModelOverride::new("grok-x".into(), None),
    );
    let ok = set_window(&state, OWNER, "gus", &json!({ "context_window": 500_000 }));
    assert_eq!(ok.status, 200, "{}", error_of(&ok));
    assert_eq!(json_of(&ok)["persisted"], false);
    assert!(record(&state, "claude:gus").get("context_window").is_none());

    // A decommissioned Grok record gets no window and gives no model.
    assert_eq!(
        spin_up(
            &state,
            OWNER,
            &spin_up_body("ada", "grok", Some("grok-x"), None)
        )
        .status,
        200
    );
    install_grok_route(&tmp, "ada", "gk-ada");
    {
        // The store is exclusive: drop it before the next request opens it.
        let store = state.open_store().unwrap();
        let mut gone = lifecycle::find_hosted_session(&*store, &["grok:ada"])
            .unwrap()
            .unwrap();
        gone.status = lifecycle::STATUS_DECOMMISSIONED.to_string();
        lifecycle::persist_hosted_session(&*store, &gone, "test").unwrap();
    }
    let unnamed = set_window(&state, OWNER, "ada", &json!({ "context_window": 500_000 }));
    assert_eq!(unnamed.status, 400);
    assert!(error_of(&unnamed).contains("name a model"));
    state.set_session_model_override(
        "gk-ada",
        crate::session_actions::ModelOverride::new("grok-x".into(), None),
    );
    let sent = set_window(&state, OWNER, "ada", &json!({ "context_window": 500_000 }));
    assert_eq!(sent.status, 200, "{}", error_of(&sent));
    assert_eq!(json_of(&sent)["persisted"], false);
    assert!(record(&state, "grok:ada").get("context_window").is_none());
    assert_eq!(tmux.pasted().len(), 2);
}

#[test]
fn another_vendor_is_refused_and_a_record_only_session_is_stored() {
    let _lock = crate::TMUX_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    write_grok_cache(&tmp);
    let state = hub(&tmp);
    let tmux = FakeTmux::install(tmp.path());
    for (persona, vendor, model, want) in [
        (
            "cy",
            "claude",
            Some("opus[1m]"),
            "claude's context window is not selectable yet",
        ),
        (
            "dee",
            "codex",
            None,
            "codex's context window is not selectable",
        ),
    ] {
        let spun = spin_up(&state, OWNER, &spin_up_body(persona, vendor, model, None));
        assert_eq!(spun.status, 200, "{}", error_of(&spun));
        let resp = set_window(
            &state,
            OWNER,
            persona,
            &json!({ "context_window": 1_000_000 }),
        );
        assert_eq!(resp.status, 400, "{vendor}");
        assert_eq!(error_of(&resp), want);
        let key = format!("{vendor}:{persona}");
        assert!(record(&state, &key).get("context_window").is_none());
    }
    // Clearing is allowed for any vendor and sends nothing.
    let cleared = set_window(&state, OWNER, "cy", &json!({ "context_window": null }));
    assert_eq!(cleared.status, 200, "{}", error_of(&cleared));
    assert_eq!(json_of(&cleared)["vendor"], "claude");
    assert_eq!(json_of(&cleared)["method"], "stored");
    assert_eq!(json_of(&cleared)["persisted"], true);

    // A Grok record with no live route: stored on the record only.
    assert_eq!(
        spin_up(
            &state,
            OWNER,
            &spin_up_body("eve", "grok", Some("grok-x"), None)
        )
        .status,
        200
    );
    let stored = set_window(
        &state,
        OWNER,
        "grok:eve",
        &json!({ "context_window": 500_000 }),
    );
    assert_eq!(stored.status, 200, "{}", error_of(&stored));
    assert_eq!(json_of(&stored)["method"], "stored");
    assert_eq!(json_of(&stored)["persisted"], true);
    assert_eq!(record(&state, "grok:eve")["context_window"], 500_000);
    assert!(tmux.pasted().is_empty());
}
