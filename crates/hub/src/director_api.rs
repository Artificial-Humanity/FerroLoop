//! `/api/v1/director-model/*`: the Owner-only Director configuration (Director model, slice 1).
//!
//! These Owner-only endpoints stage the tree and record an audit entry for each write.
//! PR review and merge continue to use the legacy policy. Generic state writers refuse the
//! reserved `fl-authority-*` keys.
//!
//! - `GET  /api/v1/director-model/setting`: `{ "setting": { "director_model", "workspace_node" } }`,
//!   the staged [`DirectorSetting`](fl_core::authority::DirectorSetting) (model `disabled` and no Workspace area by default).
//!   Any authenticated caller.
//! - `POST /api/v1/director-model/setting`: Owner only (403 otherwise). The body is a full or
//!   partial setting, `{ "director_model"?: "disabled", "workspace_node"?: "<area>" | null }`.
//!   Invalid values and unknown areas return 400. Activation or selecting an area that has a
//!   parent returns 409. Answers `{ setting, audit }`, where `audit` is the key of the audit
//!   entry, and broadcasts `director_model.setting_changed` on the `projects` channel.
//! - `POST /api/v1/director-model/parent`: Owner only (403 otherwise). The body is
//!   `{ "area": "<key>", "parent": "<key>" | null, "raise_format"?: bool }`; `parent: null` clears
//!   the link. An unknown area returns 404 and an unknown parent returns 400. A self link, a
//!   broken edited chain, damage to a previously valid chain, or adding a parent to the
//!   configured Workspace returns 409. The first parent link raises
//!   the store to format 10 (older fl builds then refuse the store), so a link on a store below
//!   format 10 is a `409` unless `raise_format` is `true`. The record's `by` is the Owner's actor
//!   name, never a body field. Answers `{ area, audit }` and broadcasts `area.parent_changed` on
//!   the `projects` channel.
//!
//! Each change writes one workspace runtime entry `fl-authority-audit-<ms>-<n>` holding
//! [`AuthorityAudit`](fl_core::authority::AuthorityAudit) (the change, who made it, the value before and after). A parent link
//! change also logs the store's own `AreaUpsert` registry event. Any other method on these
//! paths is a 405 with an `Allow` header, and any query key but `token` a 400.

use fl_core::authority::{ParentLinkError, read_director_setting};
use fl_core::store::StoreError;
use fl_exec::stamp;
use fl_store::director::{DirectorChange, DirectorEdit, DirectorEditError};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::api::store_open_failure;
use crate::auth::HubAuthority;
use crate::watch_api::refuse_unknown_keys;
use crate::{HttpRequest, HttpResponse, HubState};

pub(crate) const SETTING: &str = "/api/v1/director-model/setting";
pub(crate) const PARENT: &str = "/api/v1/director-model/parent";

/// The response for a `/api/v1/director-model/*` request, or `None` for any other request.
pub(crate) fn route(
    state: &HubState,
    authority: &HubAuthority,
    req: &HttpRequest,
) -> Option<HttpResponse> {
    let path = req.path.trim_end_matches('/');
    let allowed = match path {
        SETTING => "GET, POST",
        PARENT => "POST",
        _ => return None,
    };
    if !allowed.split(", ").any(|m| m == req.method) {
        return Some(
            error(405, format!("{path} takes only {allowed}")).with_header("Allow", allowed),
        );
    }
    if let Err(e) = refuse_unknown_keys(&req.query, &[]) {
        return Some(error(400, e));
    }
    Some(match (req.method.as_str(), path) {
        ("GET", SETTING) => handle_get_setting(state),
        ("POST", SETTING) => handle_post_setting(state, authority, req),
        _ => handle_post_parent(state, authority, req),
    })
}

fn error(status: u16, message: impl Into<String>) -> HttpResponse {
    HttpResponse::json(status, json!({ "error": message.into() }))
}

fn store_error(e: StoreError) -> HttpResponse {
    error(500, e.to_string())
}

/// The request body as a JSON object; an empty body is `{}`.
fn body_object(req: &HttpRequest) -> Result<Map<String, Value>, HttpResponse> {
    if req.body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    match serde_json::from_slice::<Value>(&req.body) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(error(400, "the JSON body must be an object")),
        Err(e) => Err(error(400, format!("invalid JSON body: {e}"))),
    }
}

fn handle_get_setting(state: &HubState) -> HttpResponse {
    let Ok(store) = state.open_store() else {
        return store_open_failure();
    };
    match read_director_setting(&*store) {
        Ok(setting) => HttpResponse::json(200, json!({ "setting": setting })),
        Err(e) => store_error(e),
    }
}

fn handle_post_setting(
    state: &HubState,
    authority: &HubAuthority,
    req: &HttpRequest,
) -> HttpResponse {
    if !authority.is_owner() {
        return error(403, "only Owner authority may change the Director setting");
    }
    let patch = match body_object(req) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    apply_edit(state, authority, DirectorEdit::Setting(patch))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ParentBody {
    area: String,
    /// Required: `null` clears the link, so leaving it out is not a silent clear.
    #[serde(default, deserialize_with = "present_or_null")]
    parent: Option<Option<String>>,
    #[serde(default)]
    raise_format: bool,
}

/// A field that is present (`Some`), with `null` as `Some(None)`; absent stays `None`.
fn present_or_null<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

pub(crate) fn edit_error(e: &DirectorEditError) -> HttpResponse {
    match e {
        DirectorEditError::InvalidSetting(_)
        | DirectorEditError::UnknownWorkspace(_)
        | DirectorEditError::InvalidRepositoryArea(_) => error(400, e.to_string()),
        DirectorEditError::UnknownRepositoryBinding => error(404, e.to_string()),
        DirectorEditError::ActivationUnavailable
        | DirectorEditError::WorkspaceHasParent(_)
        | DirectorEditError::ProjectChanged(_)
        | DirectorEditError::UnverifiedRepositoryArea(_)
        | DirectorEditError::ProjectWorkspace(_)
        | DirectorEditError::ProjectAmbiguousAssignment(_)
        | DirectorEditError::TooManyRepositoryBindings(_)
        | DirectorEditError::ProjectHasChild { .. } => error(409, e.to_string()),
        DirectorEditError::ParentLink(link) => {
            let status = match link {
                ParentLinkError::UnknownArea(_) => 404,
                ParentLinkError::UnknownParent(_) => 400,
                ParentLinkError::SelfParent(_)
                | ParentLinkError::Cycle { .. }
                | ParentLinkError::Broken { .. } => 409,
            };
            error(status, link.to_string())
        }
        DirectorEditError::FormatConsent(found) => HttpResponse::json(
            409,
            json!({
                "error": format!(
                    "a parent link raises the store to format {} (now {}); older fl builds then refuse the store. Upgrade every fl binary that opens it, then send `raise_format: true`",
                    fl_store::FORMAT_WITH_AREA_PARENT,
                    found.map_or_else(|| "unversioned".to_string(), |v| v.to_string()),
                ),
                "needs_raise_format": true,
            }),
        ),
        DirectorEditError::ProjectHasAgents(agents) => HttpResponse::json(
            409,
            crate::project_delete::DeleteError::active_agents_body(agents),
        ),
        DirectorEditError::ProjectOwnerRequired(_) => error(403, e.to_string()),
        DirectorEditError::Store(err) => error(500, err.to_string()),
    }
}

fn handle_post_parent(
    state: &HubState,
    authority: &HubAuthority,
    req: &HttpRequest,
) -> HttpResponse {
    if !authority.is_owner() {
        return error(403, "only Owner authority may change an area's parent");
    }
    let body: ParentBody = match req.json() {
        Ok(b) => b,
        Err(e) => return error(400, &e),
    };
    let Some(parent) = body.parent else {
        return error(
            400,
            "`parent` is required: an area key, or null to clear the link",
        );
    };
    apply_edit(
        state,
        authority,
        DirectorEdit::Parent {
            area: body.area,
            parent,
            raise_format: body.raise_format,
        },
    )
}

fn apply_edit(state: &HubState, authority: &HubAuthority, edit: DirectorEdit) -> HttpResponse {
    let _topology = match crate::project_config_lock::acquire_topology(&state.config.store_path) {
        Ok(guard) => guard,
        Err(err) => return crate::projects_api::init_error_response(&err),
    };
    let Ok(store) = state.open_store() else {
        return store_open_failure();
    };
    if let Err(err) = crate::project_config_edit::recover(&state.config.store_path, &store, None) {
        return crate::projects_api::init_error_response(&err);
    }
    let (change, audit) = match store.edit_director(&edit, stamp::now(), authority.actor_name()) {
        Ok(saved) => saved,
        Err(e) => return edit_error(&e),
    };
    drop(store);
    edit_response(state, change, audit)
}

pub(crate) fn edit_response(
    state: &HubState,
    change: DirectorChange,
    audit: String,
) -> HttpResponse {
    let (event, body) = match change {
        DirectorChange::Setting(setting) => (
            "director_model.setting_changed",
            json!({ "setting": setting, "audit": audit }),
        ),
        DirectorChange::Parent(area) => (
            "area.parent_changed",
            json!({ "area": area, "audit": audit }),
        ),
        DirectorChange::RepositoryBinding {
            repository,
            area,
            bound,
        } => {
            return HttpResponse::json(
                200,
                json!({ "repository": repository, "area": area, "bound": bound, "audit": audit }),
            );
        }
    };
    state.broadcast("projects", event, body.clone());
    HttpResponse::json(200, body)
}
