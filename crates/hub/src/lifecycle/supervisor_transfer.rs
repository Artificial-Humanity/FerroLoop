//! Durable cleanup ownership for a native supervisor launch, independent of exit evidence.
use super::*;
use fl_wire::identity::RouteEntry;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorTransfer {
    pub(super) generation: String,
    pub(super) thread: String,
    pub(super) daemon: launch_versions::DaemonEvidence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) stream: Option<fl_host_proto::StreamId>,
    incumbent: Option<fl_core::AgentId>,
    pub(super) assignment: fl_core::AgentId,
    // Keep the pre-transfer destination in the sensitive recovery row.
    prior_routes: BTreeMap<PathBuf, RouteEntry>,
}

impl SupervisorTransfer {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn capture(
        env: &LifecycleEnv<'_>,
        persona: &str,
        generation: &str,
        thread: &str,
        config: Option<&CheckedVendorConfig>,
        incumbent: Option<&AgentRecord>,
        assignment: fl_core::AgentId,
        previous: Option<&Self>,
    ) -> Result<Self, LifecycleError> {
        let daemon = config
            .and_then(|config| config.daemon.clone())
            .ok_or_else(|| LifecycleError::Conflict("missing native daemon evidence".into()))?;
        let mut prior_routes = BTreeMap::new();
        for path in route_table_paths(env.home_override) {
            let routes = RouteTable::load_for_write(Some(&path))
                .map_err(|e| LifecycleError::Store(e.to_string()))?;
            if let Some(entry) = routes.get(persona) {
                let prior = match previous {
                    Some(old)
                        if entry
                            .route
                            .session_identity()
                            .is_some_and(|(_, id)| id == old.thread) =>
                    {
                        old.prior_routes.get(&path)
                    }
                    _ => Some(entry),
                };
                if let Some(prior) = prior {
                    prior_routes.insert(path, prior.clone());
                }
            }
        }
        Ok(Self {
            generation: generation.into(),
            thread: thread.into(),
            daemon,
            incumbent: match previous {
                Some(old) => old.incumbent.clone(),
                None => incumbent
                    .filter(|agent| agent.status == AgentStatus::Active)
                    .map(|agent| agent.id.clone()),
            },
            prior_routes,
            assignment,
            stream: None,
        })
    }

    pub(super) fn matches(&self, record: &HostedSessionRecord) -> bool {
        record.hydration_generation.as_deref() == Some(self.generation.as_str())
            && record.vendor_session_id.as_deref() == Some(self.thread.as_str())
    }

    /// Apply the change only to the explicitly registered thread and generation. Refresh the local
    /// daemon under its own route writer lock after changing the file.
    pub(super) fn release_routes(
        &self,
        env: &LifecycleEnv<'_>,
        record: &HostedSessionRecord,
        agent: Option<&AgentRecord>,
    ) -> Result<bool, LifecycleError> {
        let retain_incumbent = self
            .incumbent
            .as_ref()
            .is_some_and(|id| agent.is_some_and(|a| a.id == *id));
        let pending = record.hydration_status != HydrationStatus::Confirmed;
        let mut owns_route = false;
        let mut external_route = false;
        for path in route_table_paths(env.home_override) {
            if !path.is_file() {
                continue;
            }
            let _lock = RouteTable::lock_registration_file(&path)
                .map_err(|e| LifecycleError::Store(e.to_string()))?;
            let mut table = RouteTable::load_for_write(Some(&path))
                .map_err(|e| LifecycleError::Store(e.to_string()))?;
            let Some(entry) = table.get(&record.persona) else {
                continue;
            };
            if entry.route.session_identity()
                != Some((record.vendor.as_str(), self.thread.as_str()))
                || entry.registered_hosted_launch(&record.persona)
                    != Some((&record.session_id, self.generation.as_str()))
            {
                external_route = true;
                continue;
            }
            owns_route = true;
            if let Some(prior) = self
                .prior_routes
                .get(&path)
                .filter(|_| pending && retain_incumbent)
            {
                table.entries.insert(record.persona.clone(), prior.clone());
            } else {
                table.entries.remove(&record.persona);
            }
            table
                .save(Some(&path))
                .map_err(|e| LifecycleError::Store(e.to_string()))?;
        }
        if env.home_override.is_none() {
            let socket = fl_wire::daemon::resolve_socket_path(None, None, None);
            if let Ok(mut client) = fl_wire::daemon::LocalClient::connect(
                &socket,
                fl_wire::daemon::DEFAULT_LOCAL_RPC_TIMEOUT,
            ) {
                client
                    .request(&fl_wire::daemon::LocalRequest::RefreshRoutes)
                    .map_err(LifecycleError::Store)?;
            }
        }
        Ok(external_route || (retain_incumbent && (pending || !owns_route)))
    }
}

pub(super) fn reusable(
    env: &LifecycleEnv<'_>,
    state: &HostedRespawnState,
    record: &HostedSessionRecord,
) -> bool {
    state
        .exit_evidence
        .startup(record)
        .is_some_and(|(stream, binding)| {
            record.vendor_session_id.as_deref() == Some(binding.thread.as_str())
                && env
                    .runtime
                    .owns_writable_host_stream(stream, &record.session_id)
                && binding.daemon.current_endpoint().is_some()
        })
}

pub(super) fn teardown<S: AgentRegistry + StateStore>(
    store: &S,
    env: &LifecycleEnv<'_>,
    mut record: HostedSessionRecord,
    by: &str,
    caller: Caller,
    mut cleanup: impl FnMut(TeardownQueueCleanup<'_>),
) -> Result<DecommissionResponse, LifecycleError> {
    let agent = store.agent_by_name(&record.persona)?;
    let policy = caller.registry_policy();
    if let Some(active) = agent.as_ref().filter(|a| a.status == AgentStatus::Active) {
        policy.check_retirement(active)?;
    }
    let mut runtime_stopped = false;
    let mut unregistered = agent
        .as_ref()
        .is_none_or(|a| a.status != AgentStatus::Active);
    if !is_decommissioned(&record) {
        let state = load_hosted_respawn_state(store, &record.session_id)?;
        let transfer = state.transfer.as_ref().filter(|t| t.matches(&record));
        let mut tombstones = Vec::new();
        if transfer.is_none() && record.runtime_spawned {
            return Err(LifecycleError::Conflict(
                "supervisor transfer cleanup requires its allocation record; ownership cannot be verified".into()
            ));
        }
        if let Some(transfer) = transfer {
            let other_seat = list_hosted_sessions(store)?.iter().any(|r| {
                r.session_id != record.session_id
                    && r.persona.eq_ignore_ascii_case(&record.persona)
                    && is_live_hosted(r)
            });
            let endpoint = transfer.daemon.current_endpoint().ok_or_else(|| LifecycleError::Conflict(
                "cannot archive the allocated supervisor thread: its daemon instance is unavailable".into(),
            ))?;
            let adapter = env.host_vendor_adapter(&record.vendor).ok_or_else(|| {
                LifecycleError::Conflict(
                    "cannot archive the allocated supervisor thread: native adapter unavailable"
                        .into(),
                )
            })?;
            adapter
                .archive_provisioned_thread(endpoint, &transfer.thread)
                .map_err(|err| LifecycleError::Conflict(err.to_string()))?;
            let keep_agent = transfer.release_routes(env, &record, agent.as_ref())?;
            if let Some(stream) = transfer.stream.as_ref()
                && env.spawn_runtime
                && env.runtime.owns_host_stream(stream, &record.session_id)
            {
                let target = hosted_tmux_target(&record.vendor, &record.persona);
                env.runtime.rollback_host_spawn(
                    stream,
                    env.runtime.unit(&target),
                    &record.session_id,
                );
                runtime_stopped = !env
                    .runtime
                    .owns_writable_host_stream(stream, &record.session_id);
            }
            push_tombstone(&mut tombstones, &transfer.thread);
            cleanup(TeardownQueueCleanup::Key(&transfer.thread));
            if !keep_agent
                && !other_seat
                && let Some(active) = agent.as_ref().filter(|a| {
                    a.status == AgentStatus::Active
                        && a.id == transfer.assignment
                        && a.role == agent_role_from_label(&record.role)
                        && a.project.eq_ignore_ascii_case(&record.project)
                })
            {
                store.retire_agent_with_policy(&active.id, stamp::now(), by, policy)?;
                unregistered = true;
            }
        }
        record.vendor_session_id = tombstones.first().cloned();
        record.tombstone_ids = tombstones;
        record.hydration_generation = None;
        record.runtime_spawned = false;
        record.status = STATUS_DECOMMISSIONED.into();
        record.stop_reason = None;
        record.launch_prerequisite_detail = None;
        record.updated_at_ms = now_ms();
        persist_hosted_session(store, &record, by)?;
    }
    delete_hosted_respawn_state(store, &record.session_id)?;
    refresh_decommission_tombstones(store, env.home_override);
    crate::discovery::invalidate_route_discovery_cache();
    Ok(DecommissionResponse {
        session_id: record.session_id,
        persona: Some(record.persona),
        mode: DecommissionMode::Teardown,
        status: STATUS_DECOMMISSIONED.into(),
        handshake_dispatched: false,
        unregistered,
        runtime_stopped,
        restore_source: None,
        prompt: None,
    })
}
