//! Owner-only staged repository bindings and advisory PR target preview.
//!
//! `POST /api/v1/director-model/pr-target-preview` requires the configured Owner
//! bearer credential. The body has `locator_project`, a positive PR `number`,
//! `expected_github_api_origin`, and an optional array of trial bindings
//! (`{repository_id, area}`). Omit the array to resolve the staged bindings.
//! The locator selects an existing GitHub
//! repository configuration. The expected origin scopes the trial IDs and must
//! match the configured origin. It never selects an outbound destination.
//! The preview writes no registry, project, or GitHub repository state. The
//! configured credential's normal token issuance and signing audits still
//! apply, including if a later check refuses the preview. The trial input and
//! result do not enter credential audits or PR policy.
//!
//! `GET /api/v1/director-model/repository-bindings` lists staged claims.
//! `POST` on that path takes the locator, PR number, expected API origin,
//! `expected_repository_id` and `area`. It corroborates the expected ID
//! with GitHub before adding or refreshing a claim. `DELETE` takes
//! `github_api_origin`, `repository_id` and `area` and revokes that claim
//! using only local data. Each mutation commits a reserved workspace record
//! and an Owner audit together. Neither previews nor bindings grant authority.

use std::num::NonZeroU64;

use fl_core::AreaRecord;
use fl_core::authority::pr_target::{
    RepositoryBindings, RepositoryKey, TrialBinding, TrialBindings, preview_scope,
};
use fl_core::state::validate_slug;
use fl_core::store::{AgentRegistry, StoreError};
use fl_exec::stamp;
use fl_github::pr::get_pr_base_repository;
use fl_store::director::{DirectorEdit, RepositoryBindingSnapshot};
use fl_store::{
    BackendKind, FerroStore, RedbStore, choose_backend, open_store_for_repository_binding,
    physical_path,
};
use serde::Deserialize;
use serde_json::json;

use crate::auth::HubAuthority;
use crate::{HttpRequest, HttpResponse, HubState};

const PREVIEW: &str = "/api/v1/director-model/pr-target-preview";
const BINDINGS: &str = "/api/v1/director-model/repository-bindings";
const MAX_REQUEST_BYTES: usize = 48 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewRequest {
    locator_project: String,
    number: NonZeroU64,
    expected_github_api_origin: String,
    trial_bindings: Option<Vec<TrialBinding>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BindRequest {
    locator_project: String,
    number: NonZeroU64,
    expected_github_api_origin: String,
    expected_repository_id: NonZeroU64,
    area: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeRequest {
    github_api_origin: String,
    repository_id: NonZeroU64,
    area: String,
}

pub(crate) fn route(state: &HubState, req: &HttpRequest) -> Option<HttpResponse> {
    let path = req.path.trim_end_matches('/');
    if !matches!(path, PREVIEW | BINDINGS) {
        return None;
    }
    // Use the configured bearer gate so a bad or cold credential cannot trigger the
    // generic session lookup's writable open, even on a refused request.
    let authority = req
        .headers
        .get("authorization")
        .and_then(|header| state.auth.configured_bearer_authority(header));
    let response = match authority {
        Some(authority) if authority.is_owner() => owner_request(state, req, path, &authority),
        Some(_) => error(403, "only Owner authority may manage or preview PR targets"),
        None => error(401, "a configured Owner bearer credential is required"),
    };
    Some(response.with_header("Cache-Control", "no-store"))
}

fn owner_request(
    state: &HubState,
    req: &HttpRequest,
    path: &str,
    authority: &HubAuthority,
) -> HttpResponse {
    let allowed = if path == PREVIEW {
        "POST"
    } else {
        "GET, POST, DELETE"
    };
    if !allowed.split(", ").any(|method| req.method == method) {
        return error(405, format!("this route takes {allowed}")).with_header("Allow", allowed);
    }
    if !req.query.is_empty() {
        return error(400, "query parameters are not supported on this route");
    }
    if req.body.len() > MAX_REQUEST_BYTES {
        return error(413, "the PR target request is too large");
    }
    match (path, req.method.as_str()) {
        (PREVIEW, _) => preview_request(state, req),
        (BINDINGS, "GET") => match read_workspace_bindings(state) {
            Ok(bindings) => HttpResponse::json(200, json!({ "bindings": bindings })),
            Err(_) => registry_unavailable(),
        },
        (BINDINGS, "POST") => bind_request(state, authority, req),
        _ => revoke_request(state, authority, req),
    }
}

fn preview_request(state: &HubState, req: &HttpRequest) -> HttpResponse {
    let Ok(input) = serde_json::from_slice::<PreviewRequest>(&req.body) else {
        return error(
            400,
            "expected locator_project, a positive PR number and expected_github_api_origin, with optional trial_bindings",
        );
    };
    let trial = match input.trial_bindings.map(TrialBindings::new).transpose() {
        Ok(bindings) => bindings,
        Err(reason) => return error(400, reason.to_string()),
    };
    let (locator_project, repository) = match verify_repository(
        state,
        &input.locator_project,
        input.number,
        &input.expected_github_api_origin,
    ) {
        Ok(verified) => verified,
        Err(resp) => return resp,
    };
    let (source, resolution) = if let Some(trial) = trial {
        let scope = match trial.target(repository.repository_id) {
            Ok(target) => {
                let Ok(areas) = read_workspace_areas(state) else {
                    return registry_unavailable();
                };
                preview_scope(target, areas)
            }
            Err(reason) => Err(reason),
        };
        ("owner_trial", resolution_json(scope))
    } else {
        let Ok(snapshot) = read_workspace_binding_snapshot(state) else {
            return registry_unavailable();
        };
        (
            "owner_staged",
            resolution_json(snapshot.bindings.scope(
                &repository,
                snapshot.areas,
                &snapshot.area_events,
            )),
        )
    };
    HttpResponse::json(
        200,
        json!({
            "advisory": true,
            "binding_source": source,
            "github_api_origin": repository.github_api_origin,
            "locator_project": locator_project,
            "number": input.number,
            "base_repository_id": repository.repository_id,
            "resolution": resolution,
        }),
    )
}

fn verify_repository(
    state: &HubState,
    locator: &str,
    number: NonZeroU64,
    expected_origin: &str,
) -> Result<(String, RepositoryKey), HttpResponse> {
    let locator_project = validate_slug(locator)
        .map_err(|_| error(400, "locator_project must be a valid project slug"))?;
    let github = &state.config.github;
    let Some(repo) = github.repo_for(&locator_project) else {
        return Err(error(
            404,
            "the locator project has no configured GitHub repository",
        ));
    };
    if !fl_github::is_owner_repo(repo) {
        return Err(error(
            503,
            "the configured GitHub repository locator is invalid",
        ));
    }
    let Some(expected_origin) = parse_origin(expected_origin) else {
        return Err(error(
            400,
            "expected_github_api_origin must be an HTTP(S) origin",
        ));
    };
    let Some(origin) = parse_api_uri(github.api()).as_ref().and_then(api_origin) else {
        return Err(error(503, "the configured GitHub API origin is invalid"));
    };
    if expected_origin != origin {
        return Err(error(
            409,
            "the expected origin differs from the configured GitHub API origin",
        ));
    }
    let Ok(reader) = github.reader(repo) else {
        return Err(error(503, "the Hub has no usable GitHub reader credential"));
    };
    let Ok(repository_id) = get_pr_base_repository(&reader, repo, number) else {
        return Err(error(
            502,
            "could not corroborate the requested PR's GitHub base repository",
        ));
    };
    Ok((
        locator_project,
        RepositoryKey {
            github_api_origin: origin,
            repository_id,
        },
    ))
}

fn resolution_json(
    scope: Result<
        fl_core::authority::pr_target::PreviewScope<'_>,
        fl_core::authority::pr_target::UnresolvedScope,
    >,
) -> serde_json::Value {
    match scope {
        Ok(scope) => json!({"status": "matched", "scope": scope}),
        Err(reason) => json!({"status": "unresolved", "reason": reason}),
    }
}

fn bind_request(state: &HubState, authority: &HubAuthority, req: &HttpRequest) -> HttpResponse {
    let Ok(input) = serde_json::from_slice::<BindRequest>(&req.body) else {
        return error(
            400,
            "expected locator_project, a positive PR number, expected_github_api_origin, expected_repository_id and area",
        );
    };
    let Ok(area) = validate_slug(&input.area) else {
        return error(400, "area must be a valid area slug");
    };
    let repository = match verify_repository(
        state,
        &input.locator_project,
        input.number,
        &input.expected_github_api_origin,
    ) {
        Ok((_, repository)) => repository,
        Err(resp) => return resp,
    };
    if repository.repository_id != input.expected_repository_id {
        return error(
            409,
            "the corroborated base repository ID differs from the expected ID",
        );
    }
    edit_binding(
        state,
        authority,
        DirectorEdit::BindRepository { repository, area },
    )
}

fn revoke_request(state: &HubState, authority: &HubAuthority, req: &HttpRequest) -> HttpResponse {
    let Ok(input) = serde_json::from_slice::<RevokeRequest>(&req.body) else {
        return error(
            400,
            "expected github_api_origin, a positive repository_id and area",
        );
    };
    let Some(github_api_origin) = parse_origin(&input.github_api_origin) else {
        return error(400, "github_api_origin must be an HTTP(S) origin");
    };
    let Ok(area) = validate_slug(&input.area) else {
        return error(400, "area must be a valid area slug");
    };
    edit_binding(
        state,
        authority,
        DirectorEdit::RevokeRepository {
            repository: RepositoryKey {
                github_api_origin,
                repository_id: input.repository_id,
            },
            area,
        },
    )
}

fn edit_binding(state: &HubState, authority: &HubAuthority, edit: DirectorEdit) -> HttpResponse {
    let _topology = match crate::project_config_lock::acquire_topology(&state.config.store_path) {
        Ok(guard) => guard,
        Err(err) => return crate::projects_api::init_error_response(&err),
    };
    match crate::project_config_edit::is_pending(&state.config.store_path) {
        Ok(false) => {}
        Ok(true) => return error(409, "the project registry has a pending config edit"),
        Err(err) => return crate::projects_api::init_error_response(&err),
    }
    let _guard = state.store_lock.lock().unwrap_or_else(|e| e.into_inner());
    let Ok((path, backend)) = workspace_registry(state) else {
        return registry_unavailable();
    };
    let Ok(store) = open_store_for_repository_binding(&path, backend) else {
        return registry_unavailable();
    };
    match store.edit_director(&edit, stamp::now(), authority.actor_name()) {
        Ok((change, audit)) => crate::director_api::edit_response(state, change, audit),
        Err(err) => crate::director_api::edit_error(&err),
    }
}

fn parse_origin(value: &str) -> Option<String> {
    parse_api_uri(value)
        .filter(|uri| uri.path() == "/")
        .as_ref()
        .and_then(api_origin)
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

fn workspace_registry(state: &HubState) -> Result<(std::path::PathBuf, BackendKind), StoreError> {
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
    Ok((path, backend))
}

fn read_workspace_areas(state: &HubState) -> Result<Vec<AreaRecord>, StoreError> {
    let _guard = state.store_lock.lock().unwrap_or_else(|e| e.into_inner());
    let (path, backend) = workspace_registry(state)?;
    match backend {
        BackendKind::Ferro => FerroStore::list_existing_areas(&path),
        BackendKind::Redb => RedbStore::open_read_only(&path, 20)?.list_areas(),
    }
}

fn read_workspace_bindings(state: &HubState) -> Result<RepositoryBindings, StoreError> {
    let _guard = state.store_lock.lock().unwrap_or_else(|e| e.into_inner());
    let (path, backend) = workspace_registry(state)?;
    match backend {
        BackendKind::Ferro => FerroStore::read_repository_bindings(&path),
        BackendKind::Redb => RedbStore::read_repository_bindings(&path, 20),
    }
}

fn read_workspace_binding_snapshot(
    state: &HubState,
) -> Result<RepositoryBindingSnapshot, StoreError> {
    let _guard = state.store_lock.lock().unwrap_or_else(|e| e.into_inner());
    let (path, backend) = workspace_registry(state)?;
    match backend {
        BackendKind::Ferro => FerroStore::read_repository_binding_snapshot(&path),
        BackendKind::Redb => RedbStore::read_repository_binding_snapshot(&path, 20),
    }
}

fn registry_unavailable() -> HttpResponse {
    error(503, "the workspace area registry is unavailable")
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
    use fl_core::state::{StateConcern, StateScope};
    use fl_core::store::StateStore;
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

        fn staged_preview(&self) -> HttpResponse {
            self.request(post(OWNER).with_json_body(&json!({
                "locator_project": "old-locator",
                "number": 14,
                "expected_github_api_origin": self.github.url(),
            })))
        }

        fn binding_payload(&self, area: &str, repository_id: u64) -> Value {
            json!({
                "locator_project": "old-locator",
                "number": 14,
                "expected_github_api_origin": self.github.url(),
                "expected_repository_id": repository_id,
                "area": area,
            })
        }

        fn binding_request(&self, method: &str, token: &str, body: Value) -> HttpResponse {
            self.request(
                HttpRequest::new(method, BINDINGS)
                    .with_header("Authorization", format!("Bearer {token}"))
                    .with_json_body(&body),
            )
        }
    }

    fn post(token: &str) -> HttpRequest {
        HttpRequest::new("POST", PREVIEW).with_header("Authorization", format!("Bearer {token}"))
    }

    #[test]
    fn repository_binding_is_durable_audited_and_advisory_on_both_backends() {
        use fl_core::authority::{AuthorityAudit, DirectorModel, read_director_setting};
        use fl_core::state::StatePayload;

        for backend in [BackendKind::Ferro, BackendKind::Redb] {
            let mut fixture = Fixture::new(backend);
            fixture.seed_areas();
            assert_eq!(
                fixture.staged_preview().json_value().unwrap()["resolution"],
                json!({"status": "unresolved", "reason": "no_binding"})
            );
            let bind = fixture.binding_request("POST", OWNER, fixture.binding_payload("TARGET", 1));
            assert_eq!(bind.status, 200, "{bind:?}");
            let value = bind.json_value().unwrap();
            assert_eq!(value["area"], "target");
            assert_eq!(value["bound"], true);
            assert_eq!(value["repository"]["repository_id"], 1);
            assert_eq!(
                value["repository"]["github_api_origin"],
                fixture.github.url()
            );
            let audit_key = value["audit"].as_str().unwrap();
            {
                let store = fixture.state.open_store().unwrap();
                let recorded = store
                    .get_state_by_key(&StateScope::Workspace, StateConcern::Runtime, audit_key)
                    .unwrap()
                    .unwrap();
                let StatePayload::Runtime(recorded) = recorded.payload else {
                    panic!("runtime audit")
                };
                let audit: AuthorityAudit = serde_json::from_value(recorded.value).unwrap();
                assert_eq!(audit.by, fixture.state.config.owner_login);
                assert_eq!(audit.change, "director_repository_binding");
                assert_eq!(audit.area.as_deref(), Some("target"));
                assert!(audit.before.is_null());
                assert_eq!(audit.after["repository"]["repository_id"], 1);
                assert_eq!(
                    read_director_setting(&*store).unwrap().director_model,
                    DirectorModel::Disabled
                );
            }
            fixture.state = HubState::new(fixture.state.config.clone());
            fixture.state.store_backend = Some(backend);
            let path = physical_path(&fixture.state.config.store_path, backend);
            let contents = fs::read(&path).unwrap();
            let listed = fixture.binding_request("GET", OWNER, Value::Null);
            assert_eq!(listed.status, 200, "{listed:?}");
            let listed = listed.json_value().unwrap();
            assert_eq!(listed["bindings"].as_array().unwrap().len(), 1);
            assert_eq!(listed["bindings"][0]["area"], "target");
            let preview = fixture.staged_preview();
            assert_eq!(preview.status, 200, "{preview:?}");
            let preview = preview.json_value().unwrap();
            assert_eq!(preview["binding_source"], "owner_staged");
            assert_eq!(preview["advisory"], true);
            assert_eq!(
                preview["resolution"],
                json!({
                    "status": "matched", "scope": {"area":"target", "stored_parents":["group"]},
                })
            );
            assert_eq!(fs::read(&path).unwrap(), contents);
            assert_eq!(
                fixture.preview(OWNER, json!([])).json_value().unwrap()["resolution"],
                json!({"status": "unresolved", "reason": "no_binding"})
            );
            assert!(
                fixture
                    .github
                    .state()
                    .requests
                    .iter()
                    .all(|call| call == &format!("GET /repos/{REPO}/pulls/14"))
            );
        }
    }

    #[test]
    fn repository_binding_handles_shared_claims_stale_areas_and_offline_revocation() {
        use fl_core::authority::AUTHORITY_AUDIT_PREFIX;

        for backend in [BackendKind::Ferro, BackendKind::Redb] {
            let mut fixture = Fixture::new(backend);
            fixture.seed_areas();
            {
                let registry = fixture.state.open_store().unwrap();
                registry
                    .upsert_area(
                        AreaRecord::new(
                            "other",
                            Some("/other".into()),
                            "fixture",
                            At::from_unix_millis(1),
                            "owner",
                        )
                        .unwrap(),
                    )
                    .unwrap();
            }
            for area in ["target", "other"] {
                let bind = fixture.binding_request("POST", OWNER, fixture.binding_payload(area, 1));
                assert_eq!(bind.status, 200, "{bind:?}");
            }
            assert_eq!(
                fixture.staged_preview().json_value().unwrap()["resolution"],
                json!({"status": "unresolved", "reason": "shared_repository"})
            );
            let token = fixture.state.config.github.token.take();
            let requests = fixture.github.state().requests.len();
            assert_eq!(fixture.staged_preview().status, 503);
            let audit_count = || {
                fixture
                    .state
                    .open_store()
                    .unwrap()
                    .list_state(Some(&StateScope::Workspace), Some(StateConcern::Runtime))
                    .unwrap()
                    .into_iter()
                    .filter(|entry| entry.slug.starts_with(AUTHORITY_AUDIT_PREFIX))
                    .count()
            };
            let prior_audit_count = audit_count();
            let revoke_fields = json!({
                "github_api_origin": fixture.github.url(),
                "repository_id": 1,
                "area": "other",
            });
            let revoke = fixture.binding_request("DELETE", OWNER, revoke_fields.clone());
            assert_eq!(revoke.status, 200, "{revoke:?}");
            assert_eq!(revoke.json_value().unwrap()["bound"], false);
            assert_eq!(audit_count(), prior_audit_count + 1);
            assert_eq!(
                fixture
                    .binding_request("DELETE", OWNER, revoke_fields)
                    .status,
                404
            );
            assert_eq!(audit_count(), prior_audit_count + 1);
            assert_eq!(fixture.github.state().requests.len(), requests);
            fixture.state.config.github.token = token;

            {
                let registry = fixture.state.open_store().unwrap();
                let mut replacement = registry.get_area("target").unwrap().unwrap();
                let at = At::from_unix_millis(20);
                registry.delete_area("target", at.clone(), "owner").unwrap();
                replacement.updated_at = at;
                registry.upsert_area(replacement).unwrap();
            }
            assert_eq!(
                fixture.staged_preview().json_value().unwrap()["resolution"],
                json!({"status": "unresolved", "reason": "stale_area"})
            );
            let bind = fixture.binding_request("POST", OWNER, fixture.binding_payload("target", 1));
            assert_eq!(bind.status, 200, "{bind:?}");
            assert_eq!(
                fixture.staged_preview().json_value().unwrap()["resolution"]["status"],
                "matched"
            );
        }
    }

    #[test]
    fn repository_binding_tracks_effective_area_events_on_both_backends() {
        use fl_core::agent::{RegistryEvent, RegistryEventKind};

        for backend in [BackendKind::Ferro, BackendKind::Redb] {
            let fixture = Fixture::new(backend);
            fixture.seed_areas();
            let bind =
                || fixture.binding_request("POST", OWNER, fixture.binding_payload("target", 1));
            let resolution =
                || fixture.staged_preview().json_value().unwrap()["resolution"].clone();
            assert_eq!(bind().status, 200);
            assert_eq!(resolution()["status"], "matched");

            let (record, seen) = {
                let store = fixture.state.open_store().unwrap();
                let record = store.get_area("target").unwrap().unwrap();
                let (_, seen) = store.registry_events_after(0).unwrap().pop().unwrap();
                assert_eq!(seen.kind, RegistryEventKind::AreaUpsert(record.clone()));
                (record, seen)
            };
            {
                let store = fixture.state.open_store().unwrap();
                // Replaying an event already present is not an effective area mutation.
                store.import_registry_events(&[seen]).unwrap();
            }
            assert_eq!(resolution()["status"], "matched");

            let stale = json!({"status": "unresolved", "reason": "stale_area"});
            let imported = RegistryEvent {
                event_id: fl_core::ids::seq_iri(1),
                at: At::from_unix_millis(0),
                by: record.by.clone(),
                kind: RegistryEventKind::AreaUpsert(record.clone()),
            };
            {
                let store = fixture.state.open_store().unwrap();
                // The imported event is older by ID and timestamp, but effective in append order.
                store.import_registry_events(&[imported]).unwrap();
                assert_eq!(store.get_area("target").unwrap().as_ref(), Some(&record));
            }
            assert_eq!(resolution(), stale);
            assert_eq!(bind().status, 200);

            {
                let store = fixture.state.open_store().unwrap();
                assert!(
                    store
                        .delete_area("target", At::from_unix_millis(20), "owner")
                        .unwrap()
                );
                store.upsert_area(record.clone()).unwrap();
                assert_eq!(store.get_area("target").unwrap().as_ref(), Some(&record));
            }
            assert_eq!(resolution(), stale);
            assert_eq!(bind().status, 200);
            assert_eq!(resolution()["status"], "matched");
        }
    }

    #[test]
    fn repository_binding_does_not_initialise_bare_redb() {
        use redb::ReadableDatabase;

        let fixture = Fixture::new(BackendKind::Redb);
        let path = &fixture.state.config.store_path;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        drop(redb::Database::create(path).unwrap());
        let before = fs::read(path).unwrap();

        let bind = fixture.binding_request("POST", OWNER, fixture.binding_payload("target", 1));
        assert_eq!(bind.status, 503, "{bind:?}");
        assert_eq!(fs::read(path).unwrap(), before);
        let database = redb::ReadOnlyDatabase::open(path).unwrap();
        let tx = database.begin_read().unwrap();
        assert!(tx.list_tables().unwrap().next().is_none());
    }

    #[test]
    fn listing_repository_bindings_does_not_read_registry_events() {
        const AGENT_EVENTS: redb::TableDefinition<u64, &str> =
            redb::TableDefinition::new("agent_events");

        let fixture = Fixture::new(BackendKind::Redb);
        fixture.seed_areas();
        let bind = fixture.binding_request("POST", OWNER, fixture.binding_payload("target", 1));
        assert_eq!(bind.status, 200, "{bind:?}");

        {
            let database = redb::Database::open(&fixture.state.config.store_path).unwrap();
            let tx = database.begin_write().unwrap();
            tx.open_table(AGENT_EVENTS)
                .unwrap()
                .insert(u64::MAX, "invalid registry event")
                .unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(fixture.staged_preview().status, 503);
        let listed = fixture.binding_request("GET", OWNER, Value::Null);
        assert_eq!(listed.status, 200, "{listed:?}");
        assert_eq!(
            listed.json_value().unwrap()["bindings"][0]["area"],
            "target"
        );
    }

    #[test]
    fn repository_binding_never_accepts_caller_identity_or_locator_as_evidence() {
        let fixture = Fixture::new(BackendKind::Ferro);
        fixture.seed_areas();
        let payload = fixture.binding_payload("target", 1);
        assert_eq!(
            fixture
                .binding_request("POST", PEER, payload.clone())
                .status,
            403
        );
        assert_eq!(
            fixture
                .request(
                    HttpRequest::new("POST", BINDINGS)
                        .with_header("X-Fl-Agent", "owner")
                        .with_json_body(&payload)
                )
                .status,
            401
        );
        let mut other_origin = payload;
        other_origin["expected_github_api_origin"] = json!("https://other.example");
        assert_eq!(
            fixture.binding_request("POST", OWNER, other_origin).status,
            409
        );
        assert!(fixture.github.state().requests.is_empty());
        let path = physical_path(&fixture.state.config.store_path, BackendKind::Ferro);
        let before = fs::read(&path).unwrap();
        for (area, id, status) in [("target", 2, 409), ("group", 1, 400), ("unknown", 1, 400)] {
            assert_eq!(
                fixture
                    .binding_request("POST", OWNER, fixture.binding_payload(area, id))
                    .status,
                status
            );
        }
        assert_eq!(fs::read(&path).unwrap(), before);
        let bind = fixture.binding_request("POST", OWNER, fixture.binding_payload("target", 1));
        assert_eq!(bind.status, 200, "{bind:?}");
        fixture.github.state().repos[0].id = 902;
        assert_eq!(
            fixture.staged_preview().json_value().unwrap()["resolution"],
            json!({"status": "unresolved", "reason": "no_binding"})
        );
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
