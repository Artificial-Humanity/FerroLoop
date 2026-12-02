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

pub(crate) fn route(state: &HubState, request: &HttpRequest) -> Option<HttpResponse> {
    if request.path.trim_end_matches('/') != IMPORT {
        return None;
    }
    if request.query.contains_key("token") {
        return Some(error(
            400,
            "registry import requires credentials in a header",
        ));
    }
    let mut headers = request.headers.clone();
    headers.remove("tailscale-user-login");
    let authority = match crate::api::authenticate_headers(state, &headers, &request.query) {
        crate::api::AuthLookup::Authorized(authority) if authority.is_owner() => authority,
        crate::api::AuthLookup::Authorized(_) => {
            return Some(error(
                403,
                "only Owner authority may import an Owner Git registry",
            ));
        }
        crate::api::AuthLookup::Rejected => return Some(error(401, "unauthorized")),
        crate::api::AuthLookup::StoreUnavailable => {
            return Some(error(503, "workspace store is unavailable"));
        }
    };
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
    Some(handle_import(state, &authority, &input.source_id))
}

fn error(status: u16, message: impl AsRef<str>) -> HttpResponse {
    HttpResponse::json(status, json!({ "error": message.as_ref() }))
}

#[cfg(not(target_os = "linux"))]
fn handle_import(_state: &HubState, _authority: &HubAuthority, _source_id: &str) -> HttpResponse {
    error(404, "Owner Git registry import is disabled")
}

#[cfg(target_os = "linux")]
fn handle_import(state: &HubState, authority: &HubAuthority, source_id: &str) -> HttpResponse {
    use fl_core::store::StoreError;
    use fl_store::{
        BACKEND_ENV, BackendKind, EVENT_ORDER_CONFLICT, FORMAT_CONSENT_REQUIRED,
        OwnerRegistryImport, choose_backend, default_socket_path_for_store, physical_path,
    };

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
    let Some(store_path) = protected_store_path(&physical_store) else {
        return error(503, "workspace store is unavailable");
    };
    if physical_path(&store_path, backend) != store_path {
        return error(
            503,
            "workspace store path is incompatible with its configured backend",
        );
    }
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
    if protected_store_path(&physical_store).as_ref() != Some(&store_path) {
        return error(409, "workspace store identity changed during verification");
    }
    if backend == BackendKind::Ferro
        && !protected_or_absent_socket(&default_socket_path_for_store(&store_path))
    {
        return error(503, "workspace store socket is unsafe");
    }
    let Ok(store) = state.open_store_at(&store_path) else {
        return error(503, "workspace store is unavailable");
    };
    if store.kind() != backend || std::path::Path::new(store.label()) != store_path {
        return error(409, "workspace store identity changed during verification");
    }
    // Pin the tip first. Even a lost response or crash after the transaction
    // cannot let a branch rewrite replace an already imported history. Repeat
    // the sync if an earlier attempt renamed the file without syncing its directory.
    if let Err(failure) = checkpoint.advance(&tip_oid) {
        return error(503, failure.to_string());
    }
    let applied = match store.import_owner_git_registry(&OwnerRegistryImport {
        events: &events,
        source_id,
        tip_oid: &tip_oid,
        by: authority.actor_name(),
        at: fl_exec::stamp::now(),
        raise_format: designation.raise_format(),
    }) {
        Ok(applied) => applied,
        Err(StoreError::InvalidState(reason))
            if reason == FORMAT_CONSENT_REQUIRED || reason == EVENT_ORDER_CONFLICT =>
        {
            return error(409, reason);
        }
        Err(_) => return error(409, "workspace store refused the verified registry history"),
    };
    HttpResponse::json(
        200,
        json!({
            "source_id": source_id,
            "verified_tip": tip_oid,
            "verified_registry_events": events.len(),
            "applied_registry_events": applied,
        }),
    )
}

#[cfg(target_os = "linux")]
fn protected_store_path(path: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    let path = path.canonicalize().ok()?;
    let service_uid = unsafe { libc::geteuid() };
    let mut components: Vec<_> = path.ancestors().collect();
    components.reverse();
    // Once each parent is checked from the root down, only root or this
    // service account can replace a following component.
    for component in components {
        let meta = fs::symlink_metadata(component).ok()?;
        let expected_kind = if component == path {
            meta.is_file()
        } else {
            meta.is_dir()
        };
        if !expected_kind
            || (meta.uid() != 0 && meta.uid() != service_uid)
            || meta.mode() & 0o022 != 0
        {
            return None;
        }
    }
    Some(path)
}

#[cfg(target_os = "linux")]
fn protected_or_absent_socket(path: &std::path::Path) -> bool {
    use std::fs;
    use std::io::ErrorKind;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    match fs::symlink_metadata(path) {
        Ok(meta) => {
            meta.file_type().is_socket()
                && (meta.uid() == 0 || meta.uid() == unsafe { libc::geteuid() })
                && meta.mode() & 0o022 == 0
        }
        Err(error) => error.kind() == ErrorKind::NotFound,
    }
}
