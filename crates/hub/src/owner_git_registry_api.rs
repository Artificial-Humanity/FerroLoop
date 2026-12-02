//! Owner-only registry import from a service-local Git source designation.

use serde::Deserialize;
use serde_json::json;

use crate::auth::HubAuthority;
use crate::{HttpRequest, HttpResponse, HubState};

const IMPORT: &str = "/api/v1/registry/git/import";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportRequest {
    source_id: String,
}

pub(crate) fn route(
    state: &HubState,
    authority: &HubAuthority,
    request: &HttpRequest,
) -> Option<HttpResponse> {
    if request.path.trim_end_matches('/') != IMPORT {
        return None;
    }
    if !authority.is_owner() {
        return Some(error(
            403,
            "only Owner authority may import an Owner Git registry",
        ));
    }
    if request.method != "POST" {
        return Some(error(405, "this route takes POST").with_header("Allow", "POST"));
    }
    if let Err(message) = crate::watch_api::refuse_unknown_keys(&request.query, &[]) {
        return Some(error(400, message));
    }
    let input: ImportRequest = match serde_json::from_slice(&request.body) {
        Ok(input) => input,
        Err(_) => {
            return Some(error(
                400,
                "expected a JSON object containing only source_id",
            ));
        }
    };
    Some(handle_import(state, &input.source_id))
}

fn error(status: u16, message: impl AsRef<str>) -> HttpResponse {
    HttpResponse::json(status, json!({ "error": message.as_ref() }))
}

#[cfg(not(target_os = "linux"))]
fn handle_import(_state: &HubState, _source_id: &str) -> HttpResponse {
    error(404, "Owner Git registry import is disabled")
}

#[cfg(target_os = "linux")]
fn handle_import(state: &HubState, source_id: &str) -> HttpResponse {
    use fl_core::agent::RegistryEventKind;
    use fl_core::store::AgentRegistry;
    use fl_store::{BACKEND_ENV, choose_backend, physical_path};

    use crate::owner_git_registry::{OwnerGitRegistrySource, read_verified_registry};
    use crate::owner_git_registry_checkpoint::{Checkpoint, CheckpointError};
    use crate::owner_git_registry_config::{OwnerGitRegistryDesignation, load};

    let catalog = match load() {
        Ok(Some(catalog)) => catalog,
        Ok(None) => return error(404, "Owner Git registry import is disabled"),
        Err(failure) => return error(503, failure.to_string()),
    };
    let backend = match state.store_backend {
        Some(backend) => backend,
        None => {
            let engine = std::env::var(BACKEND_ENV).ok();
            let Ok(backend) = choose_backend(&state.config.store_path, engine.as_deref()) else {
                return error(503, "workspace store is unavailable");
            };
            backend
        }
    };
    let physical_store = physical_path(&state.config.store_path, backend);
    let Ok(store_path) = physical_store.canonicalize() else {
        return error(503, "workspace store is unavailable");
    };
    let Some(designation) = catalog.source(source_id, &store_path) else {
        return error(
            404,
            "Owner Git registry source is not designated for this store",
        );
    };

    let source = match OwnerGitRegistrySource::new(
        designation.endpoint(),
        designation.branch_ref(),
        designation.known_hosts(),
        designation.deploy_key(),
        designation.bootstrap_oid(),
    ) {
        Ok(source) => source,
        Err(failure) => return error(503, failure.to_string()),
    };
    let checkpoint = match Checkpoint::open(
        &store_path,
        [
            source_id,
            designation.endpoint(),
            designation.branch_ref(),
            designation.bootstrap_oid(),
        ],
    ) {
        Ok(checkpoint) => checkpoint,
        Err(failure @ CheckpointError::Busy) => return error(409, failure.to_string()),
        Err(failure) => return error(503, failure.to_string()),
    };
    let floor = match checkpoint.floor() {
        Ok(floor) => floor,
        Err(failure) => return error(503, failure.to_string()),
    };
    let (tip_oid, events) = match read_verified_registry(&source, floor.as_deref()) {
        Ok(batch) => batch.into_parts(),
        Err(failure) => return error(409, failure.to_string()),
    };

    fn same_designation(
        a: &OwnerGitRegistryDesignation<'_>,
        b: &OwnerGitRegistryDesignation<'_>,
    ) -> bool {
        a.endpoint() == b.endpoint()
            && a.branch_ref() == b.branch_ref()
            && a.bootstrap_oid() == b.bootstrap_oid()
            && a.known_hosts() == b.known_hosts()
            && a.deploy_key() == b.deploy_key()
            && a.raise_format() == b.raise_format()
    }
    let still_designated = load().ok().flatten().is_some_and(|catalog| {
        catalog
            .source(source_id, &store_path)
            .is_some_and(|current| same_designation(&designation, &current))
    });
    if !still_designated {
        return error(
            409,
            "Owner Git registry source designation changed during verification",
        );
    }
    let Ok(store) = state.open_store() else {
        return error(503, "workspace store is unavailable");
    };
    if store.kind() != backend
        || std::path::Path::new(store.label())
            .canonicalize()
            .as_deref()
            .ok()
            != Some(store_path.as_path())
    {
        return error(409, "workspace store identity changed during verification");
    }
    if !designation.raise_format()
        && events.iter().any(|event| {
            matches!(&event.kind, RegistryEventKind::AreaUpsert(area) if area.parent.is_some())
        })
    {
        match store.format_version() {
            Ok(format) if format.unwrap_or_default() >= fl_store::FORMAT_WITH_AREA_PARENT => {}
            Ok(_) => return error(409, "the source designation must permit raising this store's format"),
            Err(_) => return error(503, "workspace store format is unavailable"),
        }
    }
    // Pin the tip first. Even a lost response or crash after the transaction
    // cannot let a branch rewrite replace an already imported history.
    if floor.as_deref() != Some(tip_oid.as_str())
        && let Err(failure) = checkpoint.advance(&tip_oid)
    {
        return error(503, failure.to_string());
    }
    if store.import_registry_events(&events).is_err() {
        return error(409, "workspace store refused the verified registry history");
    }
    HttpResponse::json(
        200,
        json!({
            "source_id": source_id,
            "verified_tip": tip_oid,
            "verified_registry_events": events.len(),
        }),
    )
}
