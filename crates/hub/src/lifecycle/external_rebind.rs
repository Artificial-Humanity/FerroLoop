//! Owner-authorized repair of an existing external Codex supervisor route.

use super::*;
use crate::{HubState, api, codex_route, discovery};
use fl_wire::identity::{
    ExternalRebindOutcome, RouteEntry, load_decommissioned_session_ids, load_retired_personas,
};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RebindRequest {
    #[serde(deserialize_with = "canonical_thread_id")]
    expected_incumbent_thread_id: Uuid,
    #[serde(deserialize_with = "canonical_thread_id")]
    successor_thread_id: Uuid,
    successor_cwd: String,
}

fn canonical_thread_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Uuid, D::Error> {
    let raw = String::deserialize(deserializer)?;
    Uuid::parse_str(&raw)
        .ok()
        .filter(|id| id.hyphenated().to_string() == raw)
        .ok_or_else(|| serde::de::Error::custom("expected a canonical Codex thread ID"))
}

impl RebindRequest {
    fn validate(&self) -> Result<(), LifecycleError> {
        if self.expected_incumbent_thread_id == self.successor_thread_id {
            return Err(LifecycleError::Invalid(
                "expected distinct Codex thread IDs".into(),
            ));
        }
        if !Path::new(&self.successor_cwd).is_absolute() {
            return Err(LifecycleError::Invalid(
                "successor cwd must be absolute".into(),
            ));
        }
        Ok(())
    }

    fn names_thread(&self, id: &str) -> bool {
        Uuid::parse_str(id.trim()).is_ok_and(|id| {
            id == self.expected_incumbent_thread_id || id == self.successor_thread_id
        })
    }

    fn successor_route(&self) -> VendorRoute {
        VendorRoute::codex(
            self.successor_thread_id.to_string(),
            Some(PathBuf::from(&self.successor_cwd)),
        )
    }
}

pub(crate) fn rebind(
    state: &HubState,
    persona: &str,
    request: RebindRequest,
) -> Result<Value, LifecycleError> {
    let files = state.route_files();
    let primary = files.primary();
    let legacy = files.durable_fallback(&primary);
    rebind_at_paths(state, persona, request, &primary, legacy.as_deref())
}

fn rebind_at_paths(
    state: &HubState,
    persona: &str,
    request: RebindRequest,
    primary: &Path,
    legacy: Option<&Path>,
) -> Result<Value, LifecycleError> {
    request.validate()?;
    let persona =
        validate_slug(persona).map_err(|error| LifecycleError::Invalid(error.to_string()))?;
    let env = api::lifecycle_env(state);
    with_lifecycle_fence(&env, &persona, "rebind-external-codex", |env| {
        let (assignments, agent, roots) = {
            let store = state.try_open_lifecycle_store()?;
            let assignments = protect_hosted_launch(&store)?;
            let agent = external_supervisor(&store, env, &persona, &request)?;
            let roots = project_cwds(&store, env, &agent.project)?;
            if !roots.allowed_cwds.contains(&request.successor_cwd) {
                return Err(LifecycleError::Conflict(
                    "successor cwd is outside the assigned project's allowed roots".into(),
                ));
            }
            (assignments.identity().clone(), agent, roots)
        };
        let allowed_cwds = &roots.allowed_cwds;
        #[cfg(unix)]
        let cwd_identities = allowed_cwds
            .iter()
            .map(|cwd| anchored_cwd_identity(cwd))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| {
                LifecycleError::Conflict(
                    "assigned project or workspace root is unavailable or redirects from its registered path"
                        .into(),
                )
            })?;

        let (table, fallback) = load_layout(primary, legacy)?;
        let incumbent =
            external_route(table.as_ref(), fallback.as_ref(), &persona, &request)?.clone();
        let binding = incumbent
            .route
            .codex_binding()
            .expect("validated Codex route");
        let incumbent_cwds = if let Some(cwd) = binding.cwd() {
            vec![cwd.to_str().ok_or_else(|| {
                LifecycleError::Conflict("incumbent route cwd is not UTF-8".into())
            })?]
        } else {
            allowed_cwds.iter().map(String::as_str).collect()
        };

        // Keep the persona fence, but finish all native I/O before taking publication
        // locks. Codex remains independently mutable after proof, even under those locks.
        let proof = fl_wire::CodexExternalRebindProof::connect(env.home_override)
            .map_err(LifecycleError::Conflict)?;
        proof
            .verify(
                request.expected_incumbent_thread_id,
                &incumbent_cwds,
                request.successor_thread_id,
                &request.successor_cwd,
            )
            .map_err(LifecycleError::Conflict)?;
        let outcome = {
            // Topology writers take this fence before opening the store. Hold it through
            // the final root and claim checks and publication, after all native I/O.
            let _topology = crate::project_config_lock::acquire_topology(&state.config.store_path)
                .map_err(|error| match error {
                    crate::project_init::InitError::Conflict(message) => {
                        LifecycleError::Conflict(message)
                    }
                    error => LifecycleError::Store(error.to_string()),
                })?;
            let store = state.try_open_lifecycle_store()?;
            let publication = protect_hosted_launch(&store)?;
            if publication.identity() != &assignments
                || external_supervisor(&store, env, &persona, &request)? != agent
                || project_cwds(&store, env, &agent.project)? != roots
            {
                return Err(LifecycleError::Conflict(
                    "supervisor assignment or project roots changed during verification".into(),
                ));
            }
            drop(store);

            // Take the sidecar locks in path order, as Wire deferred admission
            // and hosted supervisor transfer do.
            let _route_locks = std::iter::once(primary)
                .chain(legacy)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|path| RouteTable::lock_registration_file(path).map_err(route_io))
                .collect::<Result<Vec<_>, _>>()?;
            let (mut live_primary, mut live_fallback) = load_layout(primary, legacy)?;
            if table.is_some() != live_primary.is_some()
                || external_route(
                    live_primary.as_ref(),
                    live_fallback.as_ref(),
                    &persona,
                    &request,
                )? != &incumbent
                || fallback.as_ref().and_then(|table| table.get(&persona))
                    != live_fallback.as_ref().and_then(|table| table.get(&persona))
            {
                return Err(LifecycleError::Conflict(
                    "external Codex route changed during verification".into(),
                ));
            }
            let at = stamp::now();
            for table in live_primary.iter_mut().chain(live_fallback.iter_mut()) {
                table.upsert_external_rebind(
                    &persona,
                    request.expected_incumbent_thread_id,
                    request.successor_thread_id,
                    PathBuf::from(&request.successor_cwd),
                    at.clone(),
                );
            }
            // Markers and directories can change while waiting for sidecar locks,
            // even under the topology fence.
            let recheck_roots = || {
                let changed = || {
                    std::io::Error::other(LifecycleError::Conflict(
                        "assigned project or workspace roots changed during verification".into(),
                    ))
                };
                if fl_core::find_workspace_root(&roots.workspace_anchor) != roots.workspace {
                    return Err(changed());
                }
                #[cfg(unix)]
                if allowed_cwds
                    .iter()
                    .zip(&cwd_identities)
                    .any(|(cwd, &identity)| anchored_cwd_identity(cwd) != Some(identity))
                {
                    return Err(changed());
                }
                Ok(())
            };
            if let Some(table) = live_primary {
                let fallback = legacy.zip(live_fallback.as_ref());
                let prepared = table
                    .prepare_external_rebind(primary, fallback)
                    .map_err(route_io)?;
                if fallback.is_some() {
                    recheck_roots().map_err(route_io)?;
                }
                prepared
                    .publish_with_check(recheck_roots)
                    .map_err(route_io)?;
                ExternalRebindOutcome::Published
            } else {
                let (path, table) = legacy
                    .zip(live_fallback)
                    .expect("validated effective fallback");
                let prepared = table
                    .prepare_external_rebind_fallback(path)
                    .map_err(route_io)?;
                recheck_roots().map_err(route_io)?;
                prepared.publish().map_err(route_io)?
            }
        };
        discovery::invalidate_route_discovery_cache();
        let mut result = json!({
            "persona": persona,
            "previous_thread_id": request.expected_incumbent_thread_id,
            "thread_id": request.successor_thread_id,
            "cwd": request.successor_cwd
        });
        if let ExternalRebindOutcome::PublishedDurabilityUncertain(error) = outcome {
            result["warning"] = json!(format!(
                "Route published with uncertain durability: {error}"
            ));
        }
        Ok(result)
    })
}

fn external_supervisor(
    store: &fl_store::AnyStore,
    env: &LifecycleEnv<'_>,
    persona: &str,
    request: &RebindRequest,
) -> Result<AgentRecord, LifecycleError> {
    let agent = store
        .agent_by_name(persona)?
        .ok_or_else(|| LifecycleError::NotFound(format!("no agent assignment for `{persona}`")))?;
    if agent.status != AgentStatus::Active || !agent.role.has_review_authority() {
        return Err(LifecycleError::Conflict(
            "agent is not an active supervisor".into(),
        ));
    }
    // Refuse unreadable hosted state, including records that ordinary discovery can skip.
    for row in store.list_state(Some(&StateScope::Workspace), Some(StateConcern::Runtime))? {
        let StatePayload::Runtime(runtime) = row.payload else {
            continue;
        };
        if row.slug.starts_with(HOSTED_RESPAWN_STATE_SLUG_PREFIX) {
            let recovery: HostedRespawnState =
                serde_json::from_value(runtime.value).map_err(|_| {
                    LifecycleError::Conflict("cannot verify hosted recovery ownership".into())
                })?;
            if recovery
                .transfer
                .is_some_and(|transfer| request.names_thread(&transfer.thread))
            {
                return Err(LifecycleError::Conflict(
                    "operation conflicts with a hosted transfer".into(),
                ));
            }
            continue;
        }
        if !row.slug.starts_with(HOSTED_SLUG_PREFIX) {
            continue;
        }
        let record: HostedSessionRecord = serde_json::from_value(runtime.value).map_err(|_| {
            LifecycleError::Conflict("cannot verify hosted session ownership".into())
        })?;
        let own_persona = record.persona.eq_ignore_ascii_case(persona);
        let active_persona = own_persona
            && is_live_hosted(&record)
            && (record.hosted || record.status == STATUS_DECOMMISSIONING);
        let claimed_thread = (record.hosted || !own_persona)
            && record.vendor.eq_ignore_ascii_case(codex_route::VENDOR_ID)
            && std::iter::once(record.session_id.as_str())
                .chain(record.vendor_session_id.as_deref())
                .chain(record.tombstone_ids.iter().map(String::as_str))
                .any(|id| request.names_thread(id));
        if active_persona || claimed_thread {
            return Err(LifecycleError::Conflict(
                "operation conflicts with a hosted binding".into(),
            ));
        }
    }
    if load_retired_personas(env.home_override).contains(persona)
        || load_decommissioned_session_ids(env.home_override)
            .iter()
            .any(|id| Uuid::parse_str(id.trim()).ok() == Some(request.successor_thread_id))
    {
        return Err(LifecycleError::Conflict(
            "operation conflicts with a decommissioned binding".into(),
        ));
    }
    Ok(agent)
}

#[derive(PartialEq, Eq)]
struct ProjectCwds {
    allowed_cwds: Vec<String>,
    workspace_anchor: PathBuf,
    workspace: Option<PathBuf>,
}

fn project_cwds(
    store: &fl_store::AnyStore,
    env: &LifecycleEnv<'_>,
    project: &str,
) -> Result<ProjectCwds, LifecycleError> {
    let hub_root = env
        .hydration_start
        .or(env.workspace_root)
        .filter(|path| path.is_absolute())
        .and_then(|path| path.canonicalize().ok())
        .filter(|path| path.is_dir())
        .ok_or_else(|| LifecycleError::Conflict("Hub root is unavailable".into()))?;
    if let Some(parent) = env.workspace_root.filter(|_| env.hydration_start.is_some()) {
        let parent = parent.canonicalize().map_err(route_io)?;
        if hub_root == parent || !hub_root.starts_with(&parent) {
            return Err(LifecycleError::Conflict(
                "configured Hub root is outside its workspace anchor".into(),
            ));
        }
    }
    let headless = crate::commands::resolve_home(env.home_override)
        .and_then(|home| home.canonicalize().ok())
        .as_ref()
        == Some(&hub_root);
    let unavailable = || LifecycleError::Conflict("assigned project root is unavailable".into());
    let workspace = (!headless)
        .then(|| fl_core::find_workspace_root(&hub_root))
        .flatten();
    let scope = workspace.as_ref().unwrap_or(&hub_root);
    let area = store.get_area(project)?;
    let hub_is_project = !headless
        && hub_root
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(project));
    let candidate = resolve_project_cwd_for_area(
        store,
        project,
        area.as_ref(),
        (!headless).then_some(scope.as_path()),
        env.home_override,
        true,
    )?
    .or_else(|| hub_is_project.then(|| hub_root.display().to_string()))
    .ok_or_else(unavailable)?;
    let project =
        crate::hydration::anchored_registered_dir(Path::new(&candidate)).ok_or_else(|| {
            LifecycleError::Conflict(
                "assigned project root is unavailable or redirects from its registered path".into(),
            )
        })?;
    let (workspace_anchor, workspace) = if headless {
        // The installed service starts at HOME. Only the anchored assignment can
        // establish its workbench, which may also be a native supervisor's cwd.
        let unmarked =
            || LifecycleError::Conflict("assigned project has no marked workspace ancestor".into());
        let anchor = project.parent().ok_or_else(unmarked)?;
        let workspace = fl_core::find_workspace_root(anchor).ok_or_else(unmarked)?;
        (anchor.to_path_buf(), Some(workspace))
    } else {
        if !project.starts_with(scope)
            || (project == *scope && (workspace.is_some() || !hub_is_project))
        {
            return Err(LifecycleError::Conflict(
                "assigned project root is outside the trusted Hub workspace".into(),
            ));
        }
        (hub_root, workspace)
    };
    let allowed_cwds = std::iter::once(project.as_path())
        .chain(workspace.as_deref())
        .map(|path| {
            path.to_str().map(str::to_owned).ok_or_else(|| {
                LifecycleError::Conflict("assigned project or workspace root is not UTF-8".into())
            })
        })
        .collect::<Result<_, _>>()?;
    Ok(ProjectCwds {
        allowed_cwds,
        workspace_anchor,
        workspace,
    })
}

#[cfg(unix)]
fn anchored_cwd_identity(cwd: &str) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    let path = crate::hydration::anchored_registered_dir(Path::new(cwd))?;
    let metadata = path.symlink_metadata().ok()?;
    metadata.is_dir().then(|| (metadata.dev(), metadata.ino()))
}

fn load_layout(
    primary: &Path,
    legacy: Option<&Path>,
) -> Result<(Option<RouteTable>, Option<RouteTable>), LifecycleError> {
    let check_file = |path: &Path| match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(route_io(error)),
        Ok(_) => Err(LifecycleError::Conflict(
            "rebind requires regular route files".into(),
        )),
    };
    check_file(primary)?;
    let table = RouteTable::read_writer_file(primary).map_err(route_io)?;
    let fallback = legacy
        .map(|path| {
            check_file(path)?;
            if let (Ok(fallback), Ok(primary)) = (path.canonicalize(), primary.canonicalize())
                && fallback == primary
            {
                return Err(LifecycleError::Conflict(
                    "primary and legacy route files resolve to the same path".into(),
                ));
            }
            Ok(RouteTable::read_writer_file(path)
                .map_err(route_io)?
                .unwrap_or_default())
        })
        .transpose()?;
    Ok((table, fallback))
}

fn external_route<'a>(
    primary: Option<&'a RouteTable>,
    legacy: Option<&'a RouteTable>,
    persona: &str,
    request: &RebindRequest,
) -> Result<&'a RouteEntry, LifecycleError> {
    let incumbent = primary
        .or(legacy)
        .and_then(|table| table.get(persona))
        .filter(|entry| entry.external_codex_thread_id().is_some())
        .ok_or_else(|| {
            LifecycleError::Conflict("no explicit external Codex route for supervisor".into())
        })?;
    for table in primary.into_iter().chain(legacy) {
        if table.entries.iter().any(|(key, entry)| {
            let matches_thread = entry.route.canonical_vendor() == codex_route::VENDOR_ID
                && entry
                    .route
                    .session_identity()
                    .is_some_and(|(_, id)| request.names_thread(id));
            let hosted_claim = entry
                .registered_hosted_native_id
                .as_deref()
                .is_some_and(|id| request.names_thread(id))
                || (matches_thread
                    && (entry.hosted_id.is_some() || entry.hydration_generation.is_some()));
            hosted_claim || (key != persona && matches_thread)
        }) {
            return Err(LifecycleError::Conflict(
                "Codex thread is bound to another persona or hosted route".into(),
            ));
        }
    }
    if incumbent
        .external_codex_thread_id()
        .and_then(|id| Uuid::parse_str(id.trim()).ok())
        != Some(request.expected_incumbent_thread_id)
    {
        return Err(LifecycleError::Conflict(
            "expected incumbent Codex thread no longer matches".into(),
        ));
    }
    if let Some(fallback) = primary.and(legacy).and_then(|table| table.get(persona)) {
        let matches_predecessor = fallback.route.codex_binding().is_some_and(|binding| {
            binding
                .normalized_thread_id()
                .and_then(|id| Uuid::parse_str(id).ok())
                == Some(request.expected_incumbent_thread_id)
                && binding.cwd().is_none_or(|cwd| {
                    incumbent
                        .route
                        .codex_binding()
                        .and_then(|route| route.cwd())
                        == Some(cwd)
                })
        });
        // A process can crash between publishing the fallback and the primary. A
        // new request must prove the same transition again before finishing it.
        let exact_staged_successor = fallback.external_rebind_from
            == Some(request.expected_incumbent_thread_id)
            && fallback.external_codex_thread_id().is_some()
            && fallback.route == request.successor_route();
        if !matches_predecessor && !exact_staged_successor {
            return Err(LifecycleError::Conflict(
                "legacy route conflicts with the external Codex rebind".into(),
            ));
        }
    }
    Ok(incumbent)
}

fn route_io(error: std::io::Error) -> LifecycleError {
    if let Some(conflict @ LifecycleError::Conflict(_)) = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<LifecycleError>())
    {
        return conflict.clone();
    }
    if error.kind() == std::io::ErrorKind::TimedOut {
        LifecycleError::Conflict(error.to_string())
    } else {
        LifecycleError::Store(error.to_string())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::api::{HttpRequest, HttpResponse, handle_http_request};
    use crate::tests::{serve_mock_codex_control, test_hub_state_at};
    use std::fs;
    use std::thread::JoinHandle;
    use tempfile::TempDir;

    const OLD: &str = "10000000-0000-4000-8000-000000000001";
    const NEW: &str = "10000000-0000-4000-8000-000000000002";
    const OTHER: &str = "10000000-0000-4000-8000-000000000003";
    const STALE: &str = "10000000-0000-4000-8000-000000000004";
    const ENDPOINT: &str = "/api/v1/agents/fixture-lead/rebind-external-codex";
    const PERSONA: &str = "fixture-lead";
    const OWNER: &str = "Bearer owner-tok-secret";
    const PEER: &str = "Bearer peer-tok-secret";

    struct Fixture {
        _temp: TempDir,
        hub: HubState,
        workspace: PathBuf,
        project: PathBuf,
        routes: PathBuf,
        home: PathBuf,
        assigned: AgentRecord,
    }

    impl Fixture {
        fn new() -> Self {
            Self::at_project("FixtureProject")
        }

        fn with_nested_binding() -> Self {
            let fixture = Self::at_project("group/checkout");
            write_named_binding(&fixture.home, &fixture.project);
            fixture
        }

        fn at_project(path: &str) -> Self {
            let temp = TempDir::new().unwrap();
            let home = temp.path().join("home");
            let workspace = temp.path().join("workspace");
            let project = workspace.join(path);
            fs::create_dir_all(workspace.join("Notes")).unwrap();
            fs::create_dir_all(&project).unwrap();
            let hub = test_hub_state_at(&temp, &project, &home);
            let routes = discovery::route_table_path(Some(&home)).unwrap();
            let assigned = hub
                .open_store()
                .unwrap()
                .register_agent(RegisterAgentArgs {
                    display_name: PERSONA.into(),
                    email: Some("fixture@example.org".into()),
                    project: "fixtureproject".into(),
                    role: AgentRole::Lead,
                    extra_areas: vec!["notes".into()],
                    create_area: true,
                    replace: false,
                    at: stamp::now(),
                    by: "fixture".into(),
                })
                .unwrap();
            add_route(&routes, PERSONA, OLD, &project);
            add_route(&routes, "unrelated", OTHER, &project);
            Self {
                _temp: temp,
                hub,
                workspace,
                project,
                routes,
                home,
                assigned,
            }
        }

        fn payload(&self) -> Value {
            json!({
                "expected_incumbent_thread_id": OLD,
                "successor_thread_id": NEW,
                "successor_cwd": self.workspace,
            })
        }

        fn post(&self, authorization: &str, payload: &Value) -> HttpResponse {
            handle_http_request(
                &self.hub,
                &HttpRequest::new("POST", ENDPOINT)
                    .with_header("authorization", authorization)
                    .with_json_body(payload),
            )
        }

        fn route(&self, persona: &str) -> RouteEntry {
            RouteTable::load_for_write(Some(&self.routes))
                .unwrap()
                .get(persona)
                .unwrap()
                .clone()
        }

        fn serve(
            &self,
            respond: impl FnMut(&Value) -> Option<Value> + Send + 'static,
        ) -> JoinHandle<Vec<String>> {
            let socket = self
                .home
                .join(".codex/app-server-control/app-server-control.sock");
            fs::create_dir_all(socket.parent().unwrap()).unwrap();
            let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            let registration = fl_wire::test_isolation::register_unix_socket(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            std::thread::spawn(move || {
                let _registration = registration;
                let deadline = Instant::now() + Duration::from_secs(5);
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("Codex fixture did not receive a connection: {error}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                serve_mock_codex_control(stream, respond)
            })
        }

        fn native(
            &self,
            archive: bool,
            successor_id: &'static str,
            successor_at_project: bool,
            successor_status: &'static str,
            on_successor_read: impl FnOnce() + Send + 'static,
        ) -> JoinHandle<Vec<String>> {
            self.native_with_init(
                archive,
                successor_id,
                successor_at_project,
                successor_status,
                || {},
                on_successor_read,
            )
        }

        #[allow(clippy::too_many_arguments)]
        fn native_with_init(
            &self,
            archive: bool,
            successor_id: &'static str,
            successor_at_project: bool,
            successor_status: &'static str,
            on_initialize: impl FnOnce() + Send + 'static,
            on_successor_read: impl FnOnce() + Send + 'static,
        ) -> JoinHandle<Vec<String>> {
            let old_cwd = self.project.clone();
            let new_cwd = if successor_at_project {
                self.project.clone()
            } else {
                self.workspace.clone()
            };
            let mut on_initialize = Some(on_initialize);
            let mut on_successor_read = Some(on_successor_read);
            self.serve(move |request| {
                let params = &request["params"];
                Some(match request["method"].as_str().unwrap() {
                    "initialize" => {
                        on_initialize.take().unwrap()();
                        assert_eq!(params["capabilities"]["experimentalApi"], true);
                        json!({})
                    }
                    "thread/read" if params["threadId"] == OLD => {
                        assert_eq!(params["includeTurns"], false);
                        json!({"thread":{"id":OLD, "cwd":old_cwd, "status":{"type":"notLoaded"}}})
                    }
                    "thread/list" => {
                        assert_eq!(params, &json!({"archived":true, "limit":100, "cwd":old_cwd}));
                        let data = if archive { json!([{"id":OLD, "cwd":old_cwd}]) } else { json!([]) };
                        json!({"data":data, "nextCursor":null})
                    }
                    "thread/read" => {
                        assert_eq!(params, &json!({"threadId":NEW, "includeTurns":false}));
                        on_successor_read.take().unwrap()();
                        json!({"thread":{"id":successor_id, "cwd":new_cwd, "status":{"type":successor_status}}})
                    }
                    other => panic!("unexpected native method {other}"),
                })
            })
        }
    }

    fn write_named_binding(home: &Path, root: &Path) {
        let config = crate::project_init::user_config_path(Some(home)).unwrap();
        let root = toml_edit::Value::from(root.to_str().unwrap());
        crate::project_init::write_atomic(
            &config,
            &format!("[[project]]\nname = 'fixtureproject'\nroot = {root}\ncwd = 'workspace'\n"),
        )
        .unwrap();
    }

    fn add_route(routes: &Path, persona: &str, thread: &str, cwd: &Path) {
        let _writer = RouteTable::lock_registration_file(routes).unwrap();
        let mut table = RouteTable::load_for_write(Some(routes)).unwrap();
        table.upsert_explicit(
            persona,
            VendorRoute::codex(thread.into(), Some(cwd.into())),
            stamp::now(),
        );
        table.save(Some(routes)).unwrap();
    }

    #[test]
    fn external_rebind_requires_authenticated_owner_and_rejects_stale_or_unscoped_requests() {
        let fixture = Fixture::new();
        let before = fs::read(&fixture.routes).unwrap();
        assert_eq!(fixture.post(PEER, &fixture.payload()).status, 403);
        assert_eq!(fixture.post("", &fixture.payload()).status, 401);
        let mut stale = fixture.payload();
        stale["expected_incumbent_thread_id"] = json!(STALE);
        let response = fixture.post(OWNER, &stale);
        assert_eq!(response.status, 409);
        assert!(
            response.json_value().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("incumbent")
        );
        let mut outside = fixture.payload();
        outside["successor_cwd"] = json!(fixture.home);
        assert_eq!(fixture.post(OWNER, &outside).status, 409);
        assert_eq!(fs::read(&fixture.routes).unwrap(), before);
    }

    #[test]
    fn external_rebind_rejects_missing_archive_and_mismatched_or_unloaded_successor() {
        for (archive, successor_id, wrong_cwd, status) in [
            (false, NEW, false, "active"),
            (true, OTHER, false, "active"),
            (true, NEW, true, "active"),
            (true, NEW, false, "notLoaded"),
        ] {
            let fixture = Fixture::new();
            let before = fs::read(&fixture.routes).unwrap();
            let server = fixture.native(archive, successor_id, wrong_cwd, status, || {});
            let response = fixture.post(OWNER, &fixture.payload());
            assert_eq!(response.status, 409, "{:?}", response.json_value());
            let mut methods = vec!["initialize", "initialized", "thread/read", "thread/list"];
            if archive {
                methods.push("thread/read");
            }
            assert_eq!(server.join().unwrap(), methods);
            assert_eq!(fs::read(&fixture.routes).unwrap(), before);
        }
    }

    #[test]
    fn external_rebind_refuses_foreign_and_hosted_claims() {
        let fixture = Fixture::new();
        let successor_alias = NEW.replace('-', "");
        add_route(
            &fixture.routes,
            "other-persona",
            &successor_alias,
            &fixture.workspace,
        );
        let before = fs::read(&fixture.routes).unwrap();
        let response = fixture.post(OWNER, &fixture.payload());
        assert_eq!(response.status, 409);
        assert!(
            response.json_value().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("another persona")
        );
        assert_eq!(fs::read(&fixture.routes).unwrap(), before);

        // A native Host claim also blocks rebind when it has no entry in routes.json.
        let store = fixture.hub.open_store().unwrap();
        let record: HostedSessionRecord = serde_json::from_value(json!({
            "session_id": "codex:hosted-seat", "persona": "hosted-seat", "project": "fixtureproject",
            "role": "lead", "vendor": "codex", "node_id": "test", "hosted": true,
            "status": "running", "restart_policy": "never", "restart_count": 0,
            "hydration_dispatched": false, "created_at_ms": 1, "updated_at_ms": 1,
            "vendor_session_id": format!("urn:uuid:{NEW}"),
        })).unwrap();
        persist_hosted_session(&*store, &record, "test").unwrap();
        drop(store);
        let mut routes = RouteTable::load_for_write(Some(&fixture.routes)).unwrap();
        routes.entries.remove("other-persona");
        routes.save(Some(&fixture.routes)).unwrap();
        let response = fixture.post(OWNER, &fixture.payload());
        assert_eq!(response.status, 409);
        assert!(
            response.json_value().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("hosted binding")
        );
        assert_eq!(fixture.route(PERSONA).external_codex_thread_id(), Some(OLD));
    }

    #[test]
    fn external_rebind_updates_only_the_route_and_a_stale_request_does_not_write() {
        let fixture = Fixture::new();
        let unrelated = fixture.route("unrelated");
        let base = RouteTable::load_for_write(Some(&fixture.routes)).unwrap();
        let server = fixture.native(true, NEW, false, "active", || {});
        let response = fixture.post(OWNER, &fixture.payload());
        assert_eq!(response.status, 200, "{:?}", response.json_value());
        assert_eq!(
            server.join().unwrap(),
            [
                "initialize",
                "initialized",
                "thread/read",
                "thread/list",
                "thread/read"
            ]
        );
        let route = fixture.route(PERSONA);
        assert_eq!(route.external_codex_thread_id(), Some(NEW));
        assert_eq!(
            route.route.codex_binding().unwrap().cwd(),
            Some(fixture.workspace.as_path())
        );
        assert_eq!(fixture.route("unrelated"), unrelated);
        let store = fixture.hub.open_store().unwrap();
        assert_eq!(
            store.agent_by_name(PERSONA).unwrap(),
            Some(fixture.assigned.clone())
        );
        assert!(list_hosted_sessions(&*store).unwrap().is_empty());
        drop(store);

        let mut stale_scan = base.clone();
        stale_scan.upsert_explicit(
            PERSONA,
            VendorRoute::codex(OLD.into(), Some(fixture.project.clone())),
            fl_core::At::from_unix_millis(route.updated_at.unix_millis() + 1),
        );
        let mut live = RouteTable::load_for_write(Some(&fixture.routes)).unwrap();
        discovery::merge_route_scan(&mut live, &base, &stale_scan);
        assert_eq!(live.get(PERSONA), Some(&route));

        // A scan starting after HTTP 200 still sees fresh passive evidence for the old thread.
        fs::write(
            fixture.home.join(".codex/session_index.jsonl"),
            json!({"id": OLD, "agentName": PERSONA, "cwd": fixture.project, "updated_at": "2099-01-01T00:00:00Z"}).to_string(),
        ).unwrap();
        let base = RouteTable::load_for_write(Some(&fixture.routes)).unwrap();
        let mut scanned = base.clone();
        discovery::discover_routes_into(&mut scanned, Some(&fixture.home));
        assert_eq!(scanned.get(PERSONA), Some(&route));
        discovery::merge_route_scan(&mut live, &base, &scanned);
        assert_eq!(live.get(PERSONA), Some(&route));
        assert_eq!(route.external_rebind_from, Some(OLD.parse().unwrap()));

        let before_retry = fs::read(&fixture.routes).unwrap();
        let response = fixture.post(OWNER, &fixture.payload());
        assert_eq!(response.status, 409);
        assert!(
            response.json_value().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("expected incumbent")
        );
        assert_eq!(fs::read(&fixture.routes).unwrap(), before_retry);
    }

    #[test]
    fn external_rebind_uses_the_launchers_custom_wire_table() {
        let mut fixture = Fixture::new();
        let custom = fixture._temp.path().join("custom/routes.json");
        fixture.hub.wire_routes_path = Some(custom.clone());
        add_route(&custom, PERSONA, OLD, &fixture.project);
        let default_before = fs::read(&fixture.routes).unwrap();

        let server = fixture.native(true, NEW, false, "active", || {});
        let response = fixture.post(OWNER, &fixture.payload());
        assert_eq!(response.status, 200, "{:?}", response.json_value());
        server.join().unwrap();
        let table = RouteTable::read_writer_file(&custom).unwrap().unwrap();
        assert_eq!(
            table.get(PERSONA).unwrap().external_codex_thread_id(),
            Some(NEW)
        );
        assert_eq!(fs::read(&fixture.routes).unwrap(), default_before);
    }

    #[test]
    fn external_rebind_checks_the_route_again_after_successor_read() {
        let fixture = Fixture::new();
        let routes = fixture.routes.clone();
        let project = fixture.project.clone();
        let server = fixture.native(true, NEW, false, "idle", move || {
            add_route(&routes, PERSONA, STALE, &project);
        });
        assert_eq!(fixture.post(OWNER, &fixture.payload()).status, 409);
        assert_eq!(server.join().unwrap().last().unwrap(), "thread/read");
        assert_eq!(
            fixture.route(PERSONA).external_codex_thread_id(),
            Some(STALE)
        );
    }

    #[test]
    fn external_rebind_headless_hub_uses_the_assigned_projects_marked_workspace() {
        let mut fixture = Fixture::new();
        fixture.hub.config.repo_root = fixture.home.clone();
        let request = fixture.payload();
        // A request naming a marked workspace cannot establish its own trust anchor.
        assert_eq!(fixture.post(OWNER, &request).status, 409);

        let store = fixture.hub.open_store().unwrap();
        store
            .add_project(fixture.project.to_str().unwrap())
            .unwrap();
        drop(store);

        let decoy = fixture._temp.path().join("decoy");
        fs::create_dir_all(decoy.join("Notes")).unwrap();
        let mut untrusted = request.clone();
        untrusted["successor_cwd"] = json!(decoy);
        assert_eq!(fixture.post(OWNER, &untrusted).status, 409);

        let server = fixture.native(true, NEW, false, "active", || {});
        let response = fixture.post(OWNER, &request);
        assert_eq!(response.status, 200, "{:?}", response.json_value());
        assert_eq!(server.join().unwrap().last().unwrap(), "thread/read");
        assert_eq!(fixture.route(PERSONA).external_codex_thread_id(), Some(NEW));
    }

    #[test]
    fn external_rebind_headless_hub_refuses_a_redirected_project() {
        let mut fixture = Fixture::new();
        fixture.hub.config.repo_root = fixture.home.clone();
        let target = fixture._temp.path().join("decoy");
        fs::create_dir_all(target.join("Notes")).unwrap();
        let redirected = target.join("FixtureProject");
        fs::create_dir(&redirected).unwrap();
        let store = fixture.hub.open_store().unwrap();
        store
            .add_project(fixture.project.to_str().unwrap())
            .unwrap();
        drop(store);
        fs::remove_dir(&fixture.project).unwrap();
        std::os::unix::fs::symlink(&redirected, &fixture.project).unwrap();

        let mut payload = fixture.payload();
        payload["successor_cwd"] = json!(target);
        let response = fixture.post(OWNER, &payload);
        assert_eq!(response.status, 409);
        assert!(
            response.json_value().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("redirects")
        );
        assert_eq!(fixture.route(PERSONA).external_codex_thread_id(), Some(OLD));
    }

    #[test]
    fn external_rebind_rejects_project_symlink_outside_hub_workspace() {
        let fixture = Fixture::new();
        let outside = fixture._temp.path().join("outside");
        fs::create_dir_all(outside.join("Notes")).unwrap();
        let project = outside.join("FixtureProject");
        fs::create_dir(&project).unwrap();
        // Keep Hub's anchor in the trusted workspace; redirect the assigned project lookup.
        let hub_project = fixture.workspace.join("hub");
        fs::create_dir(&hub_project).unwrap();
        let mut fixture = fixture;
        fixture.hub.config.repo_root = hub_project;
        fs::remove_dir(&fixture.project).unwrap();
        std::os::unix::fs::symlink(&project, &fixture.project).unwrap();
        let before = fs::read(&fixture.routes).unwrap();
        for cwd in [&project, &outside] {
            let mut payload = fixture.payload();
            payload["successor_cwd"] = json!(cwd);
            let response = fixture.post(OWNER, &payload);
            assert_eq!(response.status, 409);
            assert!(
                response.json_value().unwrap()["error"]
                    .as_str()
                    .unwrap()
                    .contains("redirects")
            );
        }
        assert_eq!(fs::read(&fixture.routes).unwrap(), before);
    }

    #[test]
    fn external_rebind_rejects_a_project_symlink_to_a_workspace_sibling() {
        let mut fixture = Fixture::new();
        let sibling = fixture.workspace.join("Sibling");
        fs::create_dir(&sibling).unwrap();
        fixture.hub.config.repo_root = fixture.workspace.clone();
        fs::remove_dir(&fixture.project).unwrap();
        std::os::unix::fs::symlink(&sibling, &fixture.project).unwrap();
        let before = fs::read(&fixture.routes).unwrap();

        // Both the redirected sibling and the otherwise valid workbench root require an
        // anchored assignment. Reject before attempting to connect to Codex.
        for cwd in [&sibling, &fixture.workspace] {
            let mut payload = fixture.payload();
            payload["successor_cwd"] = json!(cwd);
            let response = fixture.post(OWNER, &payload);
            assert_eq!(response.status, 409);
            assert!(
                response.json_value().unwrap()["error"]
                    .as_str()
                    .unwrap()
                    .contains("redirects")
            );
        }
        assert_eq!(fs::read(&fixture.routes).unwrap(), before);
    }

    #[test]
    fn external_rebind_allows_the_nested_binding_root_and_refuses_its_group() {
        let fixture = Fixture::with_nested_binding();
        let before = fs::read(&fixture.routes).unwrap();
        let mut payload = fixture.payload();
        payload["successor_cwd"] = json!(fixture.project.parent().unwrap());
        let response = fixture.post(OWNER, &payload);
        assert_eq!(response.status, 409);
        assert!(
            response.json_value().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("outside the assigned project's allowed roots")
        );
        assert_eq!(fs::read(&fixture.routes).unwrap(), before);

        payload["successor_cwd"] = json!(fixture.project);
        let server = fixture.native(true, NEW, true, "idle", || {});
        let response = fixture.post(OWNER, &payload);
        assert_eq!(response.status, 200, "{:?}", response.json_value());
        assert_eq!(server.join().unwrap().last().unwrap(), "thread/read");
        let route = fixture.route(PERSONA);
        assert_eq!(route.external_codex_thread_id(), Some(NEW));
        assert_eq!(
            route.route.codex_binding().unwrap().cwd(),
            Some(fixture.project.as_path())
        );
    }

    #[test]
    fn external_rebind_refuses_a_nested_binding_move_after_native_proof() {
        let fixture = Fixture::with_nested_binding();
        let before = fs::read(&fixture.routes).unwrap();
        let store_path = fixture.hub.config.store_path.clone();
        let home = fixture.home.clone();
        let relinked = fixture.project.with_file_name("other-checkout");
        fs::create_dir(&relinked).unwrap();
        let server = fixture.native(true, NEW, false, "idle", move || {
            let _topology = crate::project_config_lock::acquire_topology(&store_path).unwrap();
            write_named_binding(&home, &relinked);
        });

        // The workspace remains valid across the move. Publication compares both roots.
        let response = fixture.post(OWNER, &fixture.payload());
        assert_eq!(
            server.join().unwrap(),
            [
                "initialize",
                "initialized",
                "thread/read",
                "thread/list",
                "thread/read"
            ]
        );
        assert_eq!(response.status, 409);
        assert!(
            response.json_value().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("project roots changed during verification")
        );
        assert_eq!(fs::read(&fixture.routes).unwrap(), before);
    }

    #[test]
    fn external_rebind_refuses_topology_contention_after_native_proof() {
        let fixture = Fixture::new();
        let store_path = fixture.hub.config.store_path.clone();
        let before = fs::read(&fixture.routes).unwrap();
        let (hold, held) = std::sync::mpsc::channel();
        let server = fixture.native(true, NEW, false, "idle", move || {
            // A topology writer can start while native proof is in progress. Keep the
            // actual project-edit fence held until after the publication attempt.
            hold.send(crate::project_config_lock::acquire_topology(&store_path).unwrap())
                .unwrap();
        });

        let response = fixture.post(OWNER, &fixture.payload());
        assert_eq!(server.join().unwrap().last().unwrap(), "thread/read");
        let _topology = held.recv().unwrap();
        assert_eq!(response.status, 409);
        assert!(
            response.json_value().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("project configuration is busy")
        );
        assert_eq!(fs::read(&fixture.routes).unwrap(), before);
    }

    #[test]
    fn external_rebind_refuses_roots_changed_during_the_sidecar_wait() {
        let changes: [fn(&Fixture); 3] = [
            |fixture| {
                fs::rename(
                    &fixture.project,
                    fixture.project.with_file_name("original-project"),
                )
                .unwrap();
                fs::create_dir(&fixture.project).unwrap();
            },
            |fixture| fs::remove_dir(fixture.workspace.join("Notes")).unwrap(),
            |fixture| fs::create_dir(fixture.project.join("Notes")).unwrap(),
        ];
        for change in changes {
            assert_external_rebind_refuses_sidecar_root_change(change);
        }
    }

    fn assert_external_rebind_refuses_sidecar_root_change(change: impl FnOnce(&Fixture)) {
        let fixture = Fixture::new();
        let legacy = fixture.routes.with_file_name("zz-legacy-routes.json");
        assert!(fixture.routes < legacy);
        add_route(&legacy, "unrelated", OTHER, &fixture.project);
        let before = fs::read(&fixture.routes).unwrap();
        let legacy_before = fs::read(&legacy).unwrap();
        let mut primary_lock = fixture.routes.as_os_str().to_owned();
        primary_lock.push(".registration.lock");
        let primary_lock = fl_store::private::open_private_lock(Path::new(&primary_lock)).unwrap();
        let server = fixture.native(true, NEW, false, "idle", || {});
        let request = serde_json::from_value(fixture.payload()).unwrap();

        let result = std::thread::scope(|scope| {
            let legacy_lock = RouteTable::lock_registration_file(&legacy).unwrap();
            let rebind = scope.spawn(|| {
                rebind_at_paths(
                    &fixture.hub,
                    PERSONA,
                    request,
                    &fixture.routes,
                    Some(&legacy),
                )
            });

            // The primary lock is taken only after the final topology and store checks.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match primary_lock.try_lock() {
                    Err(fs::TryLockError::WouldBlock) => break,
                    Err(error) => panic!("could not probe primary sidecar: {error}"),
                    Ok(()) => primary_lock.unlock().unwrap(),
                }
                assert!(
                    Instant::now() < deadline && !rebind.is_finished(),
                    "rebind did not lock the primary sidecar"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            change(&fixture);
            drop(legacy_lock);
            rebind.join().unwrap()
        });

        assert_eq!(server.join().unwrap().last().unwrap(), "thread/read");
        let error = result.unwrap_err();
        assert_eq!(error.status(), 409);
        assert!(matches!(
            error,
            LifecycleError::Conflict(text) if text.contains("roots changed during verification")
        ));
        assert_eq!(fs::read(&fixture.routes).unwrap(), before);
        assert_eq!(fs::read(&legacy).unwrap(), legacy_before);
    }

    #[test]
    fn external_rebind_preserves_sidecar_cleanup_during_final_native_read() {
        let fixture = Fixture::new();
        let legacy = fixture._temp.path().join("legacy/routes.json");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        add_route(&legacy, "unrelated", OTHER, &fixture.project);
        let paths = [fixture.routes.clone(), legacy.clone()];
        let store = fixture.hub.open_store().unwrap();
        let store_path = store.registry_path().unwrap();
        let store_kind = store.kind();
        drop(store);
        let server = fixture.native_with_init(
            true,
            NEW,
            false,
            "idle",
            {
                let store_path = store_path.clone();
                move || {
                    assert!(
                        RegistryAuthorityGuard::acquire_for_bound_file(
                            store_path, store_kind, true
                        )
                        .is_ok()
                    );
                }
            },
            move || {
                let (sent, received) = std::sync::mpsc::channel();
                let writer = std::thread::spawn(move || {
                    discovery::with_route_file_lock(|| sent.send(()).unwrap());
                });
                received.recv_timeout(Duration::from_secs(1)).unwrap();
                writer.join().unwrap();
                let _registry =
                    RegistryAuthorityGuard::acquire_for_bound_file(store_path, store_kind, true)
                        .unwrap();
                for path in paths {
                    let _writer = RouteTable::lock_registration_file_until(
                        &path,
                        Instant::now() + Duration::from_millis(20),
                    )
                    .unwrap();
                    let mut table = RouteTable::load_for_write(Some(&path)).unwrap();
                    assert!(table.entries.remove("unrelated").is_some());
                    table.save(Some(&path)).unwrap();
                }
            },
        );
        let request = serde_json::from_value(fixture.payload()).unwrap();
        rebind_at_paths(
            &fixture.hub,
            PERSONA,
            request,
            &fixture.routes,
            Some(&legacy),
        )
        .unwrap();
        assert_eq!(server.join().unwrap().last().unwrap(), "thread/read");
        let rebound = fixture.route(PERSONA);
        assert_eq!(rebound.external_codex_thread_id(), Some(NEW));
        assert!(
            RouteTable::load(Some(&fixture.routes))
                .get("unrelated")
                .is_none()
        );
        fs::remove_file(&fixture.routes).unwrap();
        let fallback = RouteTable::load(Some(&legacy));
        assert_eq!(fallback.get(PERSONA), Some(&rebound));
        assert_eq!(fallback.entries.len(), 1);
    }

    #[test]
    fn external_rebind_replaces_a_legacy_predecessor_without_touching_unrelated_rows() {
        let fixture = Fixture::new();
        let legacy = fixture._temp.path().join("legacy/routes.json");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(
            &legacy,
            json!({
                PERSONA: {"vendor": "codex", "thread_id": OLD.replace('-', "")},
                "legacy-only": {"vendor": "codex", "thread_id": OTHER, "cwd": fixture.project}
            })
            .to_string(),
        )
        .unwrap();
        let original = RouteTable::load(Some(&legacy));
        let server = fixture.native(
            true,
            "10000000000040008000000000000002",
            false,
            "active",
            || {},
        );
        let request = serde_json::from_value(fixture.payload()).unwrap();
        rebind_at_paths(
            &fixture.hub,
            PERSONA,
            request,
            &fixture.routes,
            Some(&legacy),
        )
        .unwrap();
        server.join().unwrap();

        let rebound = fixture.route(PERSONA);
        fs::remove_file(&fixture.routes).unwrap();
        let fallback = RouteTable::load(Some(&legacy));
        assert_eq!(fallback.get(PERSONA), Some(&rebound));
        assert_eq!(fallback.get("legacy-only"), original.get("legacy-only"));
    }

    #[test]
    fn external_rebind_can_advance_the_durable_fallback_after_primary_loss() {
        let fixture = Fixture::new();
        let legacy = fixture._temp.path().join("legacy/routes.json");
        let mut fallback = RouteTable::default();
        fallback.upsert_external_rebind(
            PERSONA,
            OLD.parse().unwrap(),
            NEW.parse().unwrap(),
            fixture.project.clone(),
            stamp::now(),
        );
        fallback
            .entries
            .insert("unrelated".into(), fixture.route("unrelated"));
        fallback.save(Some(&legacy)).unwrap();
        fs::remove_file(&fixture.routes).unwrap();
        let next = "10000000-0000-4000-8000-000000000005";
        for (incumbent, successor, from, to) in [
            (NEW, STALE, &fixture.project, &fixture.workspace),
            (STALE, next, &fixture.workspace, &fixture.project),
        ] {
            let old_cwd = from.clone();
            let new_cwd = to.clone();
            let server = fixture.serve(move |request| {
                let params = &request["params"];
                Some(match request["method"].as_str().unwrap() {
                    "initialize" => json!({}),
                    "thread/read" if params["threadId"] == incumbent => {
                        json!({"thread": {"id": incumbent, "cwd": old_cwd, "status": {"type": "notLoaded"}}})
                    }
                    "thread/list" => {
                        assert_eq!(
                            params,
                            &json!({"archived": true, "limit": 100, "cwd": old_cwd})
                        );
                        json!({"data": [{"id": incumbent, "cwd": old_cwd}], "nextCursor": null})
                    }
                    "thread/read" => {
                        assert_eq!(params, &json!({"threadId": successor, "includeTurns": false}));
                        json!({"thread": {"id": successor, "cwd": new_cwd, "status": {"type": "idle"}}})
                    }
                    other => panic!("unexpected native method {other}"),
                })
            });
            let request = serde_json::from_value(json!({
                "expected_incumbent_thread_id": incumbent,
                "successor_thread_id": successor,
                "successor_cwd": to,
            }))
            .unwrap();
            rebind_at_paths(
                &fixture.hub,
                PERSONA,
                request,
                &fixture.routes,
                Some(&legacy),
            )
            .unwrap();
            assert_eq!(server.join().unwrap().last().unwrap(), "thread/read");

            assert!(!fixture.routes.exists());
            let table = RouteTable::read_writer_file(&legacy).unwrap().unwrap();
            let route = table.get(PERSONA).unwrap();
            assert_eq!(route.external_codex_thread_id(), Some(successor));
            assert_eq!(route.external_rebind_from, Some(incumbent.parse().unwrap()));
            assert_eq!(table.get("unrelated"), fallback.get("unrelated"));
            fs::remove_file(
                fixture
                    .home
                    .join(".codex/app-server-control/app-server-control.sock"),
            )
            .unwrap();
        }
    }

    #[test]
    fn external_rebind_refuses_a_primary_that_supersedes_the_proven_fallback() {
        let fixture = Fixture::new();
        let legacy = fixture._temp.path().join("legacy/routes.json");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::rename(&fixture.routes, &legacy).unwrap();
        let original = fs::read(&legacy).unwrap();
        let primary = fixture.routes.clone();
        let fallback = legacy.clone();
        let server = fixture.native(true, NEW, false, "idle", move || {
            fs::copy(fallback, primary).unwrap();
        });
        let request = serde_json::from_value(fixture.payload()).unwrap();
        assert!(matches!(
            rebind_at_paths(&fixture.hub, PERSONA, request, &fixture.routes, Some(&legacy)),
            Err(LifecycleError::Conflict(text)) if text.contains("route changed")
        ));
        assert_eq!(server.join().unwrap().last().unwrap(), "thread/read");
        assert_eq!(fs::read(&fixture.routes).unwrap(), original);
        assert_eq!(fs::read(&legacy).unwrap(), original);
    }

    #[test]
    fn external_rebind_refuses_a_conflicting_fallback_or_stale_effective_incumbent() {
        let fixture = Fixture::new();
        let legacy = fixture._temp.path().join("legacy/routes.json");
        add_route(&legacy, PERSONA, STALE, &fixture.project);
        let before = fs::read(&legacy).unwrap();
        let post = || {
            let request = serde_json::from_value(fixture.payload()).unwrap();
            rebind_at_paths(
                &fixture.hub,
                PERSONA,
                request,
                &fixture.routes,
                Some(&legacy),
            )
        };
        assert!(
            matches!(post(), Err(LifecycleError::Conflict(text)) if text.contains("legacy route"))
        );
        fs::remove_file(&fixture.routes).unwrap();
        assert!(
            matches!(post(), Err(LifecycleError::Conflict(text)) if text.contains("expected incumbent"))
        );
        assert_eq!(fs::read(&legacy).unwrap(), before);
    }

    #[test]
    fn external_rebind_refuses_a_concurrent_assignment_writer() {
        let fixture = Fixture::new();
        let held = protect_hosted_launch(&fixture.hub.open_store().unwrap()).unwrap();
        let response = fixture.post(OWNER, &fixture.payload());
        assert_eq!(response.status, 409);
        assert!(
            response.json_value().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("in progress")
        );
        assert_eq!(fixture.route(PERSONA).external_codex_thread_id(), Some(OLD));
        drop(held);
    }
}
