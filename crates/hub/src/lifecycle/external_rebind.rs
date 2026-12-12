//! Owner-authorized repair of an existing external Codex supervisor route.

use super::*;
use crate::{HubState, api, discovery};
use fl_wire::identity::{RouteEntry, load_decommissioned_session_ids, load_retired_personas};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RebindRequest {
    expected_incumbent_thread_id: String,
    successor_thread_id: String,
    successor_cwd: String,
}

impl RebindRequest {
    fn validate(&self) -> Result<(), LifecycleError> {
        let native_id = |id: &str| {
            uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id)
        };
        if !native_id(&self.expected_incumbent_thread_id)
            || !native_id(&self.successor_thread_id)
            || self.expected_incumbent_thread_id == self.successor_thread_id
        {
            return Err(LifecycleError::Invalid(
                "expected distinct canonical Codex thread IDs".into(),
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
        self.expected_incumbent_thread_id == id || self.successor_thread_id == id
    }
}

pub(crate) fn rebind(
    state: &HubState,
    persona: &str,
    request: RebindRequest,
) -> Result<Value, LifecycleError> {
    request.validate()?;
    let persona =
        validate_slug(persona).map_err(|error| LifecycleError::Invalid(error.to_string()))?;
    let env = api::lifecycle_env(state);
    with_lifecycle_fence(&env, &persona, "rebind-external-codex", |env| {
        let store = state.try_open_lifecycle_store()?;
        let assignments = protect_hosted_launch(&store)?;
        let agent = external_supervisor(&store, env, &persona, &request)?;
        let allowed_cwds = project_cwds(&store, env, &agent.project)?;
        if !allowed_cwds.iter().any(|cwd| cwd == &request.successor_cwd) {
            return Err(LifecycleError::Conflict(
                "successor cwd is outside the assigned project's allowed roots".into(),
            ));
        }
        drop(store);

        let paths = route_table_paths(env.home_override);
        let (path, legacy) = paths.split_first().expect("at least one route table");
        let snapshot = RouteTable::load_for_write(Some(path)).map_err(route_io)?;
        let legacy_snapshots = load_legacy(legacy, path)?;
        let incumbent = external_route(&snapshot, &legacy_snapshots, &persona, &request)?.clone();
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

        fl_wire::verify_codex_external_rebind(
            env.home_override,
            &request.expected_incumbent_thread_id,
            &incumbent_cwds,
            &request.successor_thread_id,
            &request.successor_cwd,
        )
        .map_err(LifecycleError::Conflict)?;

        let store = state.reopen_registry_store(&assignments)?;
        if external_supervisor(&store, env, &persona, &request)? != agent
            || project_cwds(&store, env, &agent.project)? != allowed_cwds
        {
            return Err(LifecycleError::Conflict(
                "supervisor assignment or project roots changed during verification".into(),
            ));
        }
        discovery::with_route_file_lock(|| {
            // Lock the same files as the other route writers, in path order. Read from the
            // selected table again and publish only there, including on legacy fallback.
            let _locks = paths
                .iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|path| RouteTable::lock_registration_file(path).map_err(route_io))
                .collect::<Result<Vec<_>, _>>()?;
            let mut snapshot = RouteTable::load_for_write(Some(path)).map_err(route_io)?;
            let live_legacy = load_legacy(legacy, path)?;
            if external_route(&snapshot, &live_legacy, &persona, &request)? != &incumbent
                || !legacy_snapshots
                    .iter()
                    .map(|table| table.get(&persona))
                    .eq(live_legacy.iter().map(|table| table.get(&persona)))
            {
                return Err(LifecycleError::Conflict(
                    "external Codex route changed during verification".into(),
                ));
            }
            snapshot.upsert_explicit(
                &persona,
                VendorRoute::codex(
                    request.successor_thread_id.clone(),
                    Some(PathBuf::from(&request.successor_cwd)),
                ),
                stamp::now(),
            );
            snapshot.save(Some(path)).map_err(route_io)
        })?;
        discovery::invalidate_route_discovery_cache();
        Ok(json!({
            "persona": persona,
            "previous_thread_id": request.expected_incumbent_thread_id,
            "thread_id": request.successor_thread_id,
            "cwd": request.successor_cwd
        }))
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
            && record.vendor.eq_ignore_ascii_case("codex")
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
        || load_decommissioned_session_ids(env.home_override).contains(&request.successor_thread_id)
    {
        return Err(LifecycleError::Conflict(
            "operation conflicts with a decommissioned binding".into(),
        ));
    }
    Ok(agent)
}

fn project_cwds(
    store: &fl_store::AnyStore,
    env: &LifecycleEnv<'_>,
    project: &str,
) -> Result<Vec<String>, LifecycleError> {
    let workspace = env.hydration_start.and_then(fl_core::find_workspace_root);
    let project = resolve_project_cwd(
        store,
        project,
        workspace.as_deref().or(env.workspace_root),
        env.home_override,
    )?
    .and_then(|path| Path::new(&path).canonicalize().ok())
    .filter(|path| path.is_dir())
    .ok_or_else(|| LifecycleError::Conflict("assigned project root is unavailable".into()))?;
    let workspace = fl_core::find_workspace_root(&project);
    [Some(project), workspace]
        .into_iter()
        .flatten()
        .map(|path| {
            path.into_os_string().into_string().map_err(|_| {
                LifecycleError::Conflict("assigned project or workspace root is not UTF-8".into())
            })
        })
        .collect()
}

fn load_legacy(paths: &[PathBuf], primary: &Path) -> Result<Vec<RouteTable>, LifecycleError> {
    paths
        .iter()
        .filter(|path| *path != primary)
        .map(|path| RouteTable::load_for_write(Some(path)).map_err(route_io))
        .collect()
}

fn external_route<'a>(
    primary: &'a RouteTable,
    legacy: &[RouteTable],
    persona: &str,
    request: &RebindRequest,
) -> Result<&'a RouteEntry, LifecycleError> {
    let incumbent = primary
        .get(persona)
        .filter(|entry| entry.external_codex_thread_id().is_some())
        .ok_or_else(|| {
            LifecycleError::Conflict("no explicit external Codex route for supervisor".into())
        })?;
    for table in std::iter::once(primary).chain(legacy) {
        if table.entries.iter().any(|(key, entry)| {
            let matches_thread = entry.route.canonical_vendor() == "codex"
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
    if incumbent.external_codex_thread_id() != Some(&request.expected_incumbent_thread_id) {
        let successor = VendorRoute::codex(
            request.successor_thread_id.clone(),
            Some(PathBuf::from(&request.successor_cwd)),
        );
        if incumbent.route == successor {
            return Err(LifecycleError::Conflict(
                "successor is already bound at that cwd; expected incumbent no longer matches"
                    .into(),
            ));
        }
        return Err(LifecycleError::Conflict(
            "expected incumbent Codex thread no longer matches".into(),
        ));
    }
    Ok(incumbent)
}

fn route_io(error: std::io::Error) -> LifecycleError {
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
            let temp = TempDir::new().unwrap();
            let home = temp.path().join("home");
            let workspace = temp.path().join("workspace");
            let project = workspace.join("FixtureProject");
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
            let old_cwd = self.project.clone();
            let new_cwd = if successor_at_project {
                self.project.clone()
            } else {
                self.workspace.clone()
            };
            let mut on_successor_read = Some(on_successor_read);
            self.serve(move |request| {
                let params = &request["params"];
                Some(match request["method"].as_str().unwrap() {
                    "initialize" => {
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
                        json!({"data":data})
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
        add_route(&fixture.routes, "other-persona", NEW, &fixture.workspace);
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
            "vendor_session_id": NEW,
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
    fn external_rebind_updates_only_the_route_and_an_exact_retry_does_not_write() {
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

        let before_retry = fs::read(&fixture.routes).unwrap();
        let response = fixture.post(OWNER, &fixture.payload());
        assert_eq!(response.status, 409);
        assert!(
            response.json_value().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("already bound")
        );
        assert_eq!(fs::read(&fixture.routes).unwrap(), before_retry);
    }

    #[test]
    fn external_rebind_checks_the_route_again_after_native_evidence() {
        let fixture = Fixture::new();
        let routes = fixture.routes.clone();
        let project = fixture.project.clone();
        let server = fixture.native(true, NEW, false, "active", move || {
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
