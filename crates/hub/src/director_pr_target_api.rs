//! Owner-only advisory PR target preview for one configured GitHub API origin.
//!
//! `POST /api/v1/director-model/pr-target-preview` requires the configured Owner
//! bearer credential. The body has `locator_project`, a positive PR `number`,
//! `expected_github_api_origin`, and `trial_bindings`, an array of
//! `{repository_id, area}` objects. The locator selects an existing GitHub
//! repository configuration. The expected origin scopes the trial IDs and must
//! match the configured origin. It never selects an outbound destination.
//! The preview writes no registry, project, or GitHub repository state. The
//! configured credential's normal token issuance and signing audits still
//! apply, including if a later check refuses the preview. The trial input and
//! result do not enter credential audits or PR policy.

use std::num::NonZeroU64;

use fl_core::AreaRecord;
use fl_core::authority::pr_target::{TrialBinding, TrialBindings, preview_scope};
use fl_core::state::validate_slug;
use fl_core::store::{AgentRegistry, StoreError};
use fl_github::pr::get_pr_base_repository;
use fl_store::{BackendKind, FerroStore, RedbStore, choose_backend, physical_path};
use serde::Deserialize;
use serde_json::json;

use crate::{HttpRequest, HttpResponse, HubState};

const PREVIEW: &str = "/api/v1/director-model/pr-target-preview";
const MAX_REQUEST_BYTES: usize = 48 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewRequest {
    locator_project: String,
    number: NonZeroU64,
    expected_github_api_origin: String,
    trial_bindings: Vec<TrialBinding>,
}

pub(crate) fn route(state: &HubState, req: &HttpRequest) -> Option<HttpResponse> {
    if req.path.trim_end_matches('/') != PREVIEW {
        return None;
    }
    // Use the configured bearer gate so a bad or cold credential cannot trigger the
    // generic session lookup's writable open, even on a refused request.
    let authority = req
        .headers
        .get("authorization")
        .and_then(|header| state.auth.configured_bearer_authority(header));
    let response = match authority {
        Some(authority) if authority.is_owner() => preview_request(state, req),
        Some(_) => error(403, "only Owner authority may preview a PR target"),
        None => error(401, "a configured Owner bearer credential is required"),
    };
    Some(response.with_header("Cache-Control", "no-store"))
}

fn preview_request(state: &HubState, req: &HttpRequest) -> HttpResponse {
    if req.method != "POST" {
        return error(405, "this route takes POST").with_header("Allow", "POST");
    }
    if !req.query.is_empty() {
        return error(400, "query parameters are not supported on this route");
    }
    if req.body.len() > MAX_REQUEST_BYTES {
        return error(413, "the PR target preview request is too large");
    }
    let Ok(input) = serde_json::from_slice::<PreviewRequest>(&req.body) else {
        return error(
            400,
            "expected locator_project, a positive PR number, expected_github_api_origin, and trial bindings",
        );
    };
    let Ok(locator_project) = validate_slug(&input.locator_project) else {
        return error(400, "locator_project must be a valid project slug");
    };
    let bindings = match TrialBindings::new(input.trial_bindings) {
        Ok(bindings) => bindings,
        Err(reason) => return error(400, reason.to_string()),
    };

    let github = &state.config.github;
    let Some(repo) = github.repo_for(&locator_project) else {
        return error(
            404,
            "the locator project has no configured GitHub repository",
        );
    };
    if !fl_github::is_owner_repo(repo) {
        return error(503, "the configured GitHub repository locator is invalid");
    }
    let Some(expected_origin) = parse_api_uri(&input.expected_github_api_origin)
        .filter(|uri| uri.path() == "/")
        .as_ref()
        .and_then(api_origin)
    else {
        return error(400, "expected_github_api_origin must be an HTTP(S) origin");
    };
    let Some(origin) = parse_api_uri(github.api()).as_ref().and_then(api_origin) else {
        return error(503, "the configured GitHub API origin is invalid");
    };
    if expected_origin != origin {
        return error(
            409,
            "the trial binding origin differs from the configured GitHub API origin",
        );
    }
    let Ok(reader) = github.reader(repo) else {
        return error(503, "the Hub has no usable GitHub reader credential");
    };
    let Ok(repository_id) = get_pr_base_repository(&reader, repo, input.number) else {
        return error(
            502,
            "could not corroborate the requested PR's GitHub base repository",
        );
    };
    let scope = match bindings.target(repository_id) {
        Ok(target) => {
            let Ok(areas) = read_workspace_areas(state) else {
                return error(503, "the workspace area registry is unavailable");
            };
            preview_scope(target, areas)
        }
        Err(reason) => Err(reason),
    };
    let resolution = match scope {
        Ok(scope) => json!({"status": "matched", "scope": scope}),
        Err(reason) => json!({"status": "unresolved", "reason": reason}),
    };
    HttpResponse::json(
        200,
        json!({
            "advisory": true,
            "binding_source": "owner_trial",
            "github_api_origin": origin,
            "locator_project": locator_project,
            "number": input.number,
            "base_repository_id": repository_id,
            "resolution": resolution,
        }),
    )
}

fn parse_api_uri(value: &str) -> Option<ureq::http::Uri> {
    // The URI parser discards fragments, so reject them before parsing.
    if value.contains('#') {
        return None;
    }
    value.parse().ok()
}

fn api_origin(uri: &ureq::http::Uri) -> Option<String> {
    let scheme = uri.scheme_str()?;
    let authority = uri.authority()?;
    let host = authority.host().to_ascii_lowercase();
    if authority.as_str().contains('@') || uri.query().is_some() {
        return None;
    }
    let default_port = match scheme {
        "https" => 443,
        "http" if matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]") => 80,
        _ => return None,
    };
    let port_suffix = authority.as_str().strip_prefix(authority.host())?;
    let port = if port_suffix.is_empty() {
        default_port
    } else {
        port_suffix.strip_prefix(':')?.parse::<u16>().ok()?
    };
    match port {
        0 => None,
        port if port == default_port => Some(format!("{scheme}://{host}")),
        port => Some(format!("{scheme}://{host}:{port}")),
    }
}

fn read_workspace_areas(state: &HubState) -> Result<Vec<AreaRecord>, StoreError> {
    let _guard = state.store_lock.lock().unwrap_or_else(|e| e.into_inner());
    let logical_path = &state.config.store_path;
    let backend = match state.store_backend {
        Some(backend) => backend,
        None => choose_backend(
            logical_path,
            std::env::var(fl_store::BACKEND_ENV).ok().as_deref(),
        )?,
    };
    let path = physical_path(logical_path, backend);
    fl_store::recovery::admission::check_restore_admission(&path)
        .map_err(|e| StoreError::Backend(e.to_string()))?;
    match backend {
        BackendKind::Ferro => FerroStore::list_existing_areas(&path),
        BackendKind::Redb => RedbStore::open_read_only(&path, 20)?.list_areas(),
    }
}

fn error(status: u16, message: impl AsRef<str>) -> HttpResponse {
    HttpResponse::json(status, json!({"error": message.as_ref()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HubServerConfig;
    use crate::github_pr::HubGithub;
    use fl_core::at::At;
    use fl_github::fake::{FakeGithub, FakePull};
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::fs;
    use tempfile::TempDir;

    const REPO: &str = "Example/Renamed";
    const OWNER: &str = "owner-fixture-token";
    const PEER: &str = "peer-fixture-token";

    struct Fixture {
        _temp: TempDir,
        github: FakeGithub,
        state: HubState,
    }

    impl Fixture {
        fn new(backend: BackendKind) -> Self {
            let temp = TempDir::new().unwrap();
            let github = FakeGithub::start(REPO);
            let mut state = HubState::new(HubServerConfig {
                store_path: temp.path().join("workspace/store.redb"),
                repo_root: temp.path().to_path_buf(),
                github: HubGithub {
                    api_url: Some(github.url()),
                    repos: BTreeMap::from([("old-locator".into(), REPO.into())]),
                    token: Some("user-token".into()),
                    ..HubGithub::default()
                },
                owner_token: Some(OWNER.into()),
                peer_token: Some(PEER.into()),
                home_override: Some(temp.path().to_path_buf()),
                ..HubServerConfig::default()
            });
            state.store_backend = Some(backend);
            github.state().pulls.insert(
                14,
                FakePull {
                    number: 14,
                    title: "preview fixture".into(),
                    body: String::new(),
                    state: "open".into(),
                    head_ref: "feature".into(),
                    head_sha: "abc".into(),
                    base_ref: "main".into(),
                    user_login: "someone".into(),
                    merged: false,
                    merge_sha: None,
                    merge_method: None,
                    requested_reviewers: vec![],
                    commits: vec![],
                    files: vec![],
                    reviews: vec![],
                },
            );
            Self {
                _temp: temp,
                github,
                state,
            }
        }

        fn seed_areas(&self) {
            let store = self.state.open_store().unwrap();
            for (key, path, parent) in [
                ("group", None, None),
                ("target", Some("/checkout"), Some("group")),
            ] {
                store
                    .upsert_area(AreaRecord {
                        area_key: key.into(),
                        name: key.into(),
                        path: path.map(str::to_string),
                        parent: parent.map(str::to_string),
                        purpose: "fixture only".into(),
                        updated_at: At::from_unix_millis(1),
                        by: "owner".into(),
                    })
                    .unwrap();
            }
        }

        fn request(&self, request: HttpRequest) -> HttpResponse {
            crate::handle_http_request(&self.state, &request)
        }

        fn preview(&self, token: &str, bindings: Value) -> HttpResponse {
            self.request(post(token).with_json_body(&json!({
                "locator_project": "old-locator",
                "number": 14,
                "expected_github_api_origin": self.github.url(),
                "trial_bindings": bindings,
            })))
        }
    }

    fn post(token: &str) -> HttpRequest {
        HttpRequest::new("POST", PREVIEW).with_header("Authorization", format!("Bearer {token}"))
    }

    #[test]
    fn pr_target_preview_reads_the_registry_and_configured_provider_without_writing() {
        for backend in [BackendKind::Ferro, BackendKind::Redb] {
            let fixture = Fixture::new(backend);
            fixture.seed_areas();
            let path = physical_path(&fixture.state.config.store_path, backend);
            let before = fs::read(&path).unwrap();
            let modified = fs::metadata(&path).unwrap().modified().unwrap();

            let response = fixture.preview(OWNER, json!([{"repository_id": 1, "area": "TARGET"}]));
            assert_eq!(response.status, 200, "{response:?}");
            assert!(
                response
                    .headers
                    .contains(&("Cache-Control".into(), "no-store".into()))
            );
            assert_eq!(
                response.json_value().unwrap(),
                json!({
                    "advisory": true,
                    "binding_source": "owner_trial",
                    "github_api_origin": fixture.github.url(),
                    "locator_project": "old-locator",
                    "number": 14,
                    "base_repository_id": 1,
                    "resolution": {"status": "matched", "scope": {"area": "target", "stored_parents": ["group"]}},
                })
            );
            assert_eq!(fs::read(&path).unwrap(), before);
            assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
            assert_eq!(
                fixture.github.state().requests,
                [format!("GET /repos/{REPO}/pulls/14")]
            );
        }
    }

    #[test]
    fn pr_target_preview_never_falls_back_to_the_locator_for_reused_names_or_shared_ids() {
        let fixture = Fixture::new(BackendKind::Ferro);
        let shared = fixture.preview(
            OWNER,
            json!([
                {"repository_id": 1, "area": "target"},
                {"repository_id": 1, "area": "old-locator"}
            ]),
        );
        assert_eq!(shared.status, 200);
        assert_eq!(
            shared.json_value().unwrap()["resolution"],
            json!({
                "status": "unresolved", "reason": "shared_repository"
            })
        );

        fixture.github.state().repos[0].id = 902;
        let replacement = fixture.preview(OWNER, json!([{"repository_id": 1, "area": "target"}]));
        assert_eq!(replacement.status, 200);
        assert_eq!(replacement.json_value().unwrap()["base_repository_id"], 902);
        assert_eq!(
            replacement.json_value().unwrap()["resolution"],
            json!({
                "status": "unresolved", "reason": "no_binding"
            })
        );
        assert!(!fixture.state.config.store_path.parent().unwrap().exists());
    }

    #[test]
    fn pr_target_preview_rejects_unauthenticated_peers_and_invalid_input_before_io() {
        let fixture = Fixture::new(BackendKind::Redb);
        let bindings = json!([{"repository_id": 1, "area": "target"}]);
        assert_eq!(
            fixture
                .preview("unused-session-token", bindings.clone())
                .status,
            401
        );
        assert_eq!(fixture.preview(PEER, bindings).status, 403);
        let peer = post(PEER).with_header("X-Fl-Agent", "owner");
        assert_eq!(fixture.request(peer).status, 403);
        let invalid = [
            r#"{"locator_project":"old-locator","number":14,"trial_bindings":[]}"#,
            r#"{"locator_project":"old-locator","number":0,"expected_github_api_origin":"!origin!","trial_bindings":[]}"#,
            r#"{"locator_project":"old-locator","number":14,"expected_github_api_origin":"!origin!","trial_bindings":[],"api_url":"https://elsewhere.test"}"#,
            r#"{"locator_project":"old-locator","number":14,"expected_github_api_origin":"!origin!","trial_bindings":[{"repository_id":1,"repository_id":2,"area":"target"}]}"#,
            r#"{"locator_project":"old-locator","number":14,"expected_github_api_origin":"!origin!","trial_bindings":[{"repository_id":1,"area":"target"},{"repository_id":1,"area":"TARGET"}]}"#,
        ];
        for body in invalid {
            let body = body.replace("!origin!", &fixture.github.url());
            assert_eq!(fixture.request(post(OWNER).with_body(body)).status, 400);
        }
        assert_eq!(
            fixture
                .request(post(OWNER).with_body(vec![b' '; MAX_REQUEST_BYTES + 1]))
                .status,
            413
        );
        assert!(fixture.github.state().requests.is_empty());
        assert!(!fixture.state.config.store_path.parent().unwrap().exists());
    }

    #[test]
    fn pr_target_preview_refuses_an_unavailable_registry_and_inconsistent_provider_number() {
        let fixture = Fixture::new(BackendKind::Ferro);
        let bindings = json!([{"repository_id": 1, "area": "target"}]);
        assert_eq!(fixture.preview(OWNER, bindings.clone()).status, 503);
        assert!(!fixture.state.config.store_path.parent().unwrap().exists());
        fixture.github.state().pulls.get_mut(&14).unwrap().number = 15;
        assert_eq!(fixture.preview(OWNER, bindings).status, 502);
        assert!(!fixture.state.config.store_path.parent().unwrap().exists());
    }

    #[test]
    fn pr_target_preview_checks_the_trial_origin_before_io() {
        let fixture = Fixture::new(BackendKind::Ferro);
        let mut body = json!({
            "locator_project": "old-locator",
            "number": 14,
            "expected_github_api_origin": "https://EXAMPLE.TEST:443/",
            "trial_bindings": [{"repository_id": 1, "area": "target"}],
        });
        assert_eq!(
            fixture.request(post(OWNER).with_json_body(&body)).status,
            409
        );
        assert!(fixture.github.state().requests.is_empty());
        assert!(!fixture.state.config.store_path.parent().unwrap().exists());

        body["expected_github_api_origin"] = json!(format!("{}/api/v3", fixture.github.url()));
        assert_eq!(
            fixture.request(post(OWNER).with_json_body(&body)).status,
            400
        );
        assert!(fixture.github.state().requests.is_empty());

        body["expected_github_api_origin"] = json!(format!("{}/", fixture.github.url()));
        body["trial_bindings"] = json!([]);
        assert_eq!(
            fixture.request(post(OWNER).with_json_body(&body)).status,
            200
        );
        assert_eq!(
            fixture.github.state().requests,
            [format!("GET /repos/{REPO}/pulls/14")]
        );
    }

    #[test]
    fn pr_target_preview_rejects_a_fragment_in_the_expected_origin_before_io() {
        let fixture = Fixture::new(BackendKind::Ferro);
        let body = json!({
            "locator_project": "old-locator",
            "number": 14,
            "expected_github_api_origin": format!("{}/#fragment", fixture.github.url()),
            "trial_bindings": [{"repository_id": 1, "area": "target"}],
        });

        let response = fixture.request(post(OWNER).with_json_body(&body));
        assert_eq!(response.status, 400);
        assert_eq!(
            response.json_value().unwrap(),
            json!({"error": "expected_github_api_origin must be an HTTP(S) origin"})
        );
        assert!(fixture.github.state().requests.is_empty());
        assert!(!fixture.state.config.store_path.parent().unwrap().exists());
    }

    #[test]
    fn pr_target_preview_rejects_a_fragment_in_the_configured_api_base_before_io() {
        let mut fixture = Fixture::new(BackendKind::Ferro);
        fixture.state.config.github.api_url = Some(format!("{}/#fragment", fixture.github.url()));

        let response = fixture.preview(OWNER, json!([{"repository_id": 1, "area": "target"}]));
        assert_eq!(response.status, 503);
        assert_eq!(
            response.json_value().unwrap(),
            json!({"error": "the configured GitHub API origin is invalid"})
        );
        assert!(fixture.github.state().requests.is_empty());
        assert!(!fixture.state.config.store_path.parent().unwrap().exists());
    }

    #[test]
    fn pr_target_preview_normalizes_https_origin_without_the_api_path() {
        let deployment = "https://EXAMPLE.TEST:443/api/v3".parse().unwrap();
        let expected = "https://example.test/".parse().unwrap();
        assert_eq!(api_origin(&deployment), Some("https://example.test".into()));
        assert_eq!(api_origin(&deployment), api_origin(&expected));
        assert_eq!(
            api_origin(&"https://example.test:8443".parse().unwrap()),
            Some("https://example.test:8443".into())
        );
        assert_eq!(api_origin(&"http://example.test".parse().unwrap()), None);
    }
}
