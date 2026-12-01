//! `/api/v1/director-model/*`: the Owner-only Director configuration (Director model, slice 1).
//!
//! These Owner-only endpoints stage the tree and record an audit entry for each write.
//! PR review and merge continue to use the legacy policy. Generic state writers refuse the
//! reserved `fl-authority-*` keys.
//!
//! - `GET  /api/v1/director-model/setting`: `{ "setting": { "director_model", "workspace_node" } }`,
//!   the staged [`DirectorSetting`] (model `disabled` and no Workspace area by default).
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
//! [`AuthorityAudit`] (the change, who made it, the value before and after). A parent link
//! change also logs the store's own `AreaUpsert` registry event. Any other method on these
//! paths is a 405 with an `Allow` header, and any query key but `token` a 400.

use std::collections::BTreeMap;

use fl_core::agent::AreaRecord;
use fl_core::authority::{
    AuthorityAudit, DirectorSetting, ParentLinkError, read_director_setting, relink_area,
    write_authority_audit, write_director_setting,
};
use fl_core::store::{AgentRegistry, StoreError};
use fl_exec::stamp;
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
    let Ok(store) = state.open_store() else {
        return store_open_failure();
    };
    // A stored setting that no longer reads is replaced from the default, so the Owner can
    // always repair it here.
    let before = read_director_setting(&*store).ok();
    let mut value = serde_json::to_value(before.clone().unwrap_or_default()).unwrap_or_default();
    if let Some(obj) = value.as_object_mut() {
        for (k, v) in patch {
            obj.insert(k, v);
        }
    }
    let setting = match serde_json::from_value::<DirectorSetting>(value)
        .map_err(|e| format!("invalid Director setting: {e}"))
        .and_then(DirectorSetting::validated)
    {
        Ok(s) => s,
        Err(e) => return error(400, e),
    };
    if setting.enabled() {
        return error(
            409,
            "Director review activation is unavailable in this release",
        );
    }
    if let Some(key) = setting.workspace_node.as_deref() {
        match store.get_area(key) {
            Ok(Some(area)) if area.parent.is_some() => {
                return error(409, format!("Workspace area `{key}` must have no parent"));
            }
            Ok(Some(_)) => {}
            Ok(None) => return error(400, format!("`workspace_node`: unknown area `{key}`")),
            Err(e) => return store_error(e),
        }
    }
    let at = stamp::now();
    let by = authority.actor_name().to_string();
    let saved = match write_director_setting(&*store, &setting, at.clone(), &by) {
        Ok(s) => s,
        Err(e) => return store_error(e),
    };
    let audit = AuthorityAudit {
        change: "director_setting".into(),
        by,
        at_ms: at.unix_millis(),
        area: None,
        before: before.map_or(Value::Null, |b| serde_json::to_value(b).unwrap_or_default()),
        after: serde_json::to_value(&saved).unwrap_or_default(),
    };
    let audit_key = match write_authority_audit(&*store, &audit, at) {
        Ok(k) => k,
        Err(e) => return store_error(e),
    };
    drop(store);
    let body = json!({ "setting": saved, "audit": audit_key });
    state.broadcast("projects", "director_model.setting_changed", body.clone());
    HttpResponse::json(200, body)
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

fn parent_link_error(e: &ParentLinkError) -> HttpResponse {
    let status = match e {
        ParentLinkError::UnknownArea(_) => 404,
        ParentLinkError::UnknownParent(_) => 400,
        ParentLinkError::SelfParent(_)
        | ParentLinkError::Cycle { .. }
        | ParentLinkError::Broken { .. } => 409,
    };
    error(status, e.to_string())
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
    let Ok(store) = state.open_store() else {
        return store_open_failure();
    };
    let areas: BTreeMap<String, AreaRecord> = match store.list_areas() {
        Ok(list) => list.into_iter().map(|a| (a.area_key.clone(), a)).collect(),
        Err(e) => return store_error(e),
    };
    let mut rec = match relink_area(&areas, &body.area, parent.as_deref()) {
        Ok(r) => r,
        Err(e) => return parent_link_error(&e),
    };
    if rec.parent.is_some() {
        let setting = match read_director_setting(&*store) {
            Ok(s) => s,
            Err(e) => return store_error(e),
        };
        if setting.workspace_node.as_deref() == Some(rec.area_key.as_str()) {
            return error(
                409,
                format!("Workspace area `{}` must have no parent", rec.area_key),
            );
        }
    }
    if rec.parent.is_some() && !body.raise_format {
        match store.format_version() {
            Ok(Some(v)) if v >= fl_store::FORMAT_WITH_AREA_PARENT => {}
            Ok(found) => {
                return HttpResponse::json(
                    409,
                    json!({
                        "error": format!(
                            "a parent link raises the store to format {} (now {}); older fl builds then refuse the store. Upgrade every fl binary that opens it, then send `raise_format: true`",
                            fl_store::FORMAT_WITH_AREA_PARENT,
                            found.map_or_else(|| "unversioned".to_string(), |v| v.to_string()),
                        ),
                        "needs_raise_format": true,
                    }),
                );
            }
            Err(e) => return store_error(e),
        }
    }
    let before = areas.get(&rec.area_key).and_then(|a| a.parent.clone());
    let at = stamp::now();
    let by = authority.actor_name().to_string();
    rec.updated_at = at.clone();
    rec.by = by.clone();
    let saved = match store.upsert_area(rec) {
        Ok(s) => s,
        Err(e) => return store_error(e),
    };
    let audit = AuthorityAudit {
        change: "area_parent".into(),
        by,
        at_ms: at.unix_millis(),
        area: Some(saved.area_key.clone()),
        before: before.map_or(Value::Null, Value::String),
        after: saved.parent.clone().map_or(Value::Null, Value::String),
    };
    let audit_key = match write_authority_audit(&*store, &audit, at) {
        Ok(k) => k,
        Err(e) => return store_error(e),
    };
    drop(store);
    let body = json!({ "area": saved, "audit": audit_key });
    state.broadcast("projects", "area.parent_changed", body.clone());
    HttpResponse::json(200, body)
}
