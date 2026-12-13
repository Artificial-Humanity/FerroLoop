//! Durable release of one archived hosted launch before its external successor is published.

use super::*;

const ACTOR: &str = "owner:codex-handback";

/// Kept in the sensitive recovery row. A completed receipt carries no launch allocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedHandback {
    generation: String,
    predecessor: Uuid,
    successor: Uuid,
    successor_route: VendorRoute,
    assignment: fl_core::AgentId,
    predecessor_route: VendorRoute,
    primary: PathBuf,
    fallback: Option<PathBuf>,
    #[serde(default)]
    published: bool,
}

impl HostedHandback {
    pub(in crate::lifecycle) fn generation(&self) -> &str {
        &self.generation
    }

    pub(super) fn reserves(&self, request: &RebindRequest) -> bool {
        !self.published && self.names_request_thread(request)
    }

    fn names_request_thread(&self, request: &RebindRequest) -> bool {
        [self.predecessor, self.successor].into_iter().any(|id| {
            id == request.expected_incumbent_thread_id || id == request.successor_thread_id
        })
    }
}

fn hosted_id(persona: &str) -> String {
    format!("{}:{persona}", codex_route::VENDOR_ID)
}

pub(in crate::lifecycle) fn handback_for_persona<S: StateStore>(
    store: &S,
    persona: &str,
) -> Result<Option<HostedHandback>, LifecycleError> {
    let Some(entry) = store.get_state_by_key(
        &StateScope::Workspace,
        StateConcern::Runtime,
        &hosted_respawn_state_slug(&hosted_id(&persona.to_ascii_lowercase())),
    )?
    else {
        return Ok(None);
    };
    // Preserve ordinary recovery's policy for older or malformed rows without a handback.
    let StatePayload::Runtime(mut runtime) = entry.payload else {
        return Ok(None);
    };
    runtime
        .value
        .as_object_mut()
        .and_then(|fields| fields.remove("handback"))
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| conflict("cannot verify hosted handback intent"))
}

pub(in crate::lifecycle) fn reject_pending_handback<S: StateStore>(
    store: &S,
    persona: &str,
) -> Result<(), LifecycleError> {
    if handback_for_persona(store, persona)?.is_some_and(|handback| !handback.published) {
        return Err(conflict(
            "hosted supervisor handback is pending; retry the exact handback",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HandbackState {
    record: HostedSessionRecord,
    recovery: HostedRespawnState,
    siblings: Vec<HostedSessionRecord>,
    predecessor_tombstoned: bool,
}

impl HandbackState {
    pub(super) fn load(
        store: &fl_store::AnyStore,
        env: &LifecycleEnv<'_>,
        agent: &AgentRecord,
        request: &RebindRequest,
    ) -> Result<Self, LifecycleError> {
        let id = hosted_id(&agent.name_key);
        let session_slug = hosted_session_slug(&id);
        let recovery_slug = hosted_respawn_state_slug(&id);
        let generation = request
            .expected_hosted_hydration_generation
            .as_deref()
            .unwrap();
        let old = request.expected_incumbent_thread_id.to_string();
        let mut record = None;
        let mut recovery = None;
        let mut siblings = Vec::new();
        let mut other_transfers = BTreeSet::new();

        for row in store.list_state(Some(&StateScope::Workspace), Some(StateConcern::Runtime))? {
            let StatePayload::Runtime(runtime) = row.payload else {
                continue;
            };
            if row.slug.starts_with(HOSTED_RESPAWN_STATE_SLUG_PREFIX) {
                let candidate: HostedRespawnState = serde_json::from_value(runtime.value)
                    .map_err(|_| conflict("cannot verify hosted recovery ownership"))?;
                if row.slug == recovery_slug {
                    recovery = Some(candidate);
                } else if candidate.transfer.as_ref().is_some_and(|transfer| {
                    request.names_thread(&transfer.thread)
                        || transfer.generation == generation
                        || transfer.assignment == agent.id
                }) || candidate
                    .handback
                    .as_ref()
                    .is_some_and(|other| other.names_request_thread(request))
                {
                    return Err(conflict("operation conflicts with another hosted transfer"));
                } else if candidate.transfer.is_some()
                    || candidate.handback.is_some_and(|other| !other.published)
                {
                    other_transfers.insert(row.slug);
                }
            } else if row.slug.starts_with(HOSTED_SLUG_PREFIX) {
                let candidate: HostedSessionRecord = serde_json::from_value(runtime.value)
                    .map_err(|_| conflict("cannot verify hosted session ownership"))?;
                if row.slug == session_slug {
                    record = Some(candidate);
                } else {
                    if std::iter::once(candidate.session_id.as_str())
                        .chain(candidate.vendor_session_id.as_deref())
                        .chain(candidate.tombstone_ids.iter().map(String::as_str))
                        .any(|id| request.names_thread(id))
                        || candidate.hydration_generation.as_deref() == Some(generation)
                    {
                        return Err(conflict("operation conflicts with another hosted binding"));
                    }
                    if candidate.persona.eq_ignore_ascii_case(&agent.name_key)
                        || candidate
                            .session_id
                            .split_once(':')
                            .is_some_and(|(_, name)| name.eq_ignore_ascii_case(&agent.name_key))
                    {
                        siblings.push(candidate);
                    }
                }
            }
        }

        let record = record.ok_or_else(|| conflict("missing canonical hosted Codex supervisor"))?;
        let recovery = recovery.ok_or_else(|| conflict("missing hosted supervisor allocation"))?;
        if record.session_id != id
            || record.persona != agent.name_key
            || record.vendor != codex_route::VENDOR_ID
            || !record.hosted
            || !record.supervisor_transfer
            || record.vendor_session_id.as_deref() != Some(&old)
            || agent.role != agent_role_from_label(&record.role)
            || !agent.project.eq_ignore_ascii_case(&record.project)
            || record
                .tombstone_ids
                .iter()
                .any(|id| Uuid::parse_str(id.trim()).ok() == Some(request.successor_thread_id))
        {
            return Err(conflict(
                "hosted Codex supervisor or assignment does not match",
            ));
        }
        let released = is_decommissioned(&record);
        if let Some(intent) = &recovery.handback
            && (intent.generation != generation
                || intent.predecessor != request.expected_incumbent_thread_id
                || intent.successor != request.successor_thread_id
                || intent.successor_route != request.successor_route()
                || intent.assignment != agent.id
                || (intent.published && (!released || recovery.transfer.is_some())))
        {
            return Err(conflict(
                "request does not match the recorded hosted handback",
            ));
        }
        if released {
            if recovery.handback.is_none()
                || record.hydration_generation.is_some()
                || record.runtime_spawned
                || !record.tombstone_ids.contains(&old)
            {
                return Err(conflict("hosted predecessor is already decommissioned"));
            }
        } else if record.status != STATUS_RUNNING
            || !record.runtime_spawned
            || record.hydration_generation.as_deref() != Some(generation)
            || record.decommission_prepared_at_ms.is_some()
        {
            return Err(conflict(
                "hosted predecessor does not own the expected running launch",
            ));
        }
        if !released || recovery.transfer.is_some() {
            let stream = recovery
                .transfer
                .as_ref()
                .and_then(|transfer| transfer.handback_stream(&record, generation, &agent.id))
                .ok_or_else(|| {
                    conflict("hosted supervisor allocation does not match the exact launch")
                })?;
            if recovery
                .exit_evidence
                .bound_stream(&record)
                .is_some_and(|bound| bound != stream)
            {
                return Err(conflict(
                    "hosted supervisor has conflicting launch evidence",
                ));
            }
        }
        for sibling in &siblings {
            if sibling.vendor.eq_ignore_ascii_case(codex_route::VENDOR_ID)
                || sibling.persona != agent.name_key
                || sibling.session_id != format!("{}:{}", sibling.vendor, sibling.persona)
                || sibling.status != STATUS_STOPPED
                || sibling.stop_reason.as_deref() != Some(STOP_REASON_CLEAN_EXIT)
                || sibling.supervisor_transfer
                || other_transfers.contains(&hosted_respawn_state_slug(&sibling.session_id))
            {
                return Err(conflict(
                    "another hosted session may still run or recover for this persona",
                ));
            }
        }
        let tombstones = load_decommissioned_session_ids(env.home_override);
        if load_retired_personas(env.home_override).contains(&agent.name_key)
            || tombstones
                .iter()
                .any(|id| Uuid::parse_str(id.trim()).ok() == Some(request.successor_thread_id))
        {
            return Err(conflict(
                "operation conflicts with a decommissioned binding",
            ));
        }
        Ok(Self {
            record,
            recovery,
            siblings,
            predecessor_tombstoned: tombstones.contains(&old),
        })
    }

    pub(super) fn owns_route(&self, entry: &RouteEntry, request: &RebindRequest) -> bool {
        let generation = request
            .expected_hosted_hydration_generation
            .as_deref()
            .unwrap();
        entry.registered_hosted_launch(&self.record.persona)
            == Some((self.record.session_id.as_str(), generation))
            && entry.route.session_identity()
                == Some((
                    codex_route::VENDOR_ID,
                    self.record.vendor_session_id.as_deref().unwrap(),
                ))
            && entry.external_rebind_from.is_none()
    }

    pub(super) fn predecessor(
        &self,
        primary_path: &Path,
        fallback_path: Option<&Path>,
        primary: Option<&RouteTable>,
        fallback: Option<&RouteTable>,
        request: &RebindRequest,
    ) -> Result<VendorRoute, LifecycleError> {
        let persona = &self.record.persona;
        let effective = primary
            .or(fallback)
            .ok_or_else(|| conflict("the handback route files disappeared"))?
            .get(persona);
        let intent = self.recovery.handback.as_ref();
        let predecessor = match intent {
            Some(intent)
                if intent.primary == primary_path
                    && intent.fallback.as_deref() == fallback_path =>
            {
                &intent.predecessor_route
            }
            Some(_) => return Err(conflict("the handback route file layout changed")),
            None => {
                &effective
                    .ok_or_else(|| conflict("no effective hosted predecessor route"))?
                    .route
            }
        };
        if predecessor.session_identity()
            != Some((
                codex_route::VENDOR_ID,
                self.record.vendor_session_id.as_deref().unwrap(),
            ))
        {
            return Err(conflict(
                "the staged predecessor route does not match the allocation",
            ));
        }
        let decommissioned = is_decommissioned(&self.record);
        let released = decommissioned && self.recovery.transfer.is_none();
        let published = intent.is_some_and(|intent| intent.published);
        let compatible = |entry: &RouteEntry| {
            (released && request.is_exact_successor(entry, persona))
                || (!published && self.owns_route(entry, request) && &entry.route == predecessor)
        };
        // Discovery can prune the old route after an interrupted release. The exact
        // durable stage can finish only once the Store and tombstone both fence the
        // predecessor, and every remaining claim still agrees with the stage.
        let pruned_from_pending_stage =
            intent.is_some() && !published && decommissioned && self.predecessor_tombstoned;
        if !effective.map_or(pruned_from_pending_stage, compatible) {
            return Err(conflict(
                "effective route does not match the hosted handback",
            ));
        }
        for table in primary.into_iter().chain(fallback) {
            if published && !table.get(persona).is_some_and(compatible) {
                return Err(conflict("a published handback route changed"));
            }
            for (key, entry) in &table.entries {
                if key == persona {
                    if !compatible(entry) {
                        return Err(conflict(
                            "primary and fallback disagree on hosted handback ownership",
                        ));
                    }
                } else if key.eq_ignore_ascii_case(persona)
                    || entry.persona.eq_ignore_ascii_case(persona)
                    || entry.hosted_id.as_deref().is_some_and(|id| {
                        id.split_once(':')
                            .is_some_and(|(_, owner)| owner.eq_ignore_ascii_case(persona))
                    })
                    || entry.hydration_generation == request.expected_hosted_hydration_generation
                    || entry
                        .registered_hosted_native_id
                        .as_deref()
                        .is_some_and(|id| request.names_thread(id))
                    || entry
                        .route
                        .session_identity()
                        .is_some_and(|(_, id)| request.names_thread(id))
                {
                    return Err(conflict("operation conflicts with another route claim"));
                }
            }
        }
        Ok(predecessor.clone())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn release(
        &mut self,
        store: &fl_store::AnyStore,
        env: &LifecycleEnv<'_>,
        agent: &AgentRecord,
        request: &RebindRequest,
        predecessor: &VendorRoute,
        primary: &Path,
        mut fallback: Option<(&Path, &mut RouteTable)>,
    ) -> Result<(), LifecycleError> {
        if !env.spawn_runtime {
            return Err(conflict("handback requires native Host inventory"));
        }
        for sibling in &self.siblings {
            let target = hosted_tmux_target(&sibling.vendor, &sibling.persona);
            if sibling
                .tmux_target
                .as_ref()
                .is_some_and(|unit| unit != &target)
                || sibling.host_session_id.as_ref().is_some_and(|id| {
                    host_session_id_for_target(Some(&target)).as_ref() != Some(id)
                })
                || sibling
                    .pid
                    .into_iter()
                    .chain(sibling.runtime_leader_pid)
                    .any(claude_pid_is_alive)
                || env.runtime.presence(&target) != RuntimePresence::Gone
                || env.runtime.preflight_implicit_spawn(&target)?
                    != NativeSpawnAdmission::NativeVacant
            {
                return Err(conflict(
                    "cannot prove the stopped sibling's runtime slot is released",
                ));
            }
        }

        let id = &self.record.session_id;
        let generation = request
            .expected_hosted_hydration_generation
            .as_deref()
            .unwrap();
        if !is_decommissioned(&self.record) {
            let transfer = self
                .recovery
                .transfer
                .as_ref()
                .expect("unreleased allocation");
            let stream = transfer
                .handback_stream(&self.record, generation, &agent.id)
                .expect("validated handback allocation")
                .clone();
            let host = &stream.host;
            if env.runtime.native_host_instance().as_ref() != Some(host) {
                return Err(conflict("recorded supervisor Host instance is unavailable"));
            }
            if self.recovery.handback.is_none() {
                if !env.runtime.owns_host_stream(&stream, id) {
                    return Err(conflict(
                        "cannot prove live ownership of the recorded supervisor stream",
                    ));
                }
                // A volatile primary may vanish on reboot. Preserve its verified incumbent
                // in an empty durable slot before recording the intent or stopping Host.
                if let Some((path, table)) = fallback.as_mut()
                    && table.get(&self.record.persona).is_none()
                {
                    let entry = RouteTable::read_writer_file(primary)
                        .map_err(route_io)?
                        .and_then(|table| table.get(&self.record.persona).cloned())
                        .filter(|entry| {
                            self.owns_route(entry, request) && &entry.route == predecessor
                        })
                        .ok_or_else(|| {
                            conflict("hosted predecessor vanished before durable staging")
                        })?;
                    table.entries.insert(self.record.persona.clone(), entry);
                    if let ExternalRebindOutcome::PublishedDurabilityUncertain(error) = table
                        .prepare_external_rebind_fallback(path)
                        .map_err(route_io)?
                        .publish()
                        .map_err(route_io)?
                    {
                        return Err(route_io(error));
                    }
                }
                self.recovery.handback = Some(HostedHandback {
                    generation: generation.into(),
                    predecessor: request.expected_incumbent_thread_id,
                    successor: request.successor_thread_id,
                    successor_route: request.successor_route(),
                    assignment: agent.id.clone(),
                    predecessor_route: predecessor.clone(),
                    primary: primary.into(),
                    fallback: fallback.as_ref().map(|(path, _)| path.to_path_buf()),
                    published: false,
                });
                save_hosted_respawn_state(store, id, &self.recovery, ACTOR)?;
            }

            env.runtime
                .stop_transfer_stream(Some(host), Some(&stream), id)?;
            // With no epoch this inventory-only check requires the entire canonical
            // slot to be free. A replacement epoch cannot slip through an exact stop.
            env.runtime.stop_transfer_stream(Some(host), None, id)?;
            self.record.status = STATUS_DECOMMISSIONED.into();
            self.record.runtime_spawned = false;
            self.record.hydration_generation = None;
            self.record.stop_reason = None;
            self.record.launch_prerequisite_detail = None;
            self.record.pid = None;
            self.record.pid_start_time = None;
            self.record.runtime_leader_pid = None;
            self.record.updated_at_ms = now_ms();
            push_tombstone(
                &mut self.record.tombstone_ids,
                &request.expected_incumbent_thread_id.to_string(),
            );
            persist_hosted_session(store, &self.record, ACTOR)?;
        } else if env.runtime.preflight_implicit_spawn(&hosted_tmux_target(
            &self.record.vendor,
            &self.record.persona,
        ))? != NativeSpawnAdmission::NativeVacant
        {
            return Err(conflict("the released supervisor runtime slot is occupied"));
        }

        // Host is stopped and the Store denies the old admission. Fence passive
        // rediscovery and dispatch before any external successor becomes visible.
        let old = request.expected_incumbent_thread_id.to_string();
        let mut tombstones = load_decommissioned_session_ids(env.home_override);
        if tombstones.insert(old.clone()) {
            fl_wire::identity::save_decommissioned_session_ids(env.home_override, &tombstones)
                .map_err(route_io)?;
        }
        if !load_decommissioned_session_ids(env.home_override).contains(&old) {
            return Err(conflict(
                "could not verify the archived predecessor tombstone",
            ));
        }
        if self.recovery.transfer.take().is_some() {
            self.recovery.exit_evidence.clear_launch();
            save_hosted_respawn_state(store, id, &self.recovery, ACTOR)?;
        }
        Ok(())
    }

    pub(super) fn complete(&mut self, store: &fl_store::AnyStore) -> Result<(), LifecycleError> {
        let receipt = self.recovery.handback.as_mut().expect("released handback");
        if !receipt.published {
            receipt.published = true;
            save_hosted_respawn_state(store, &self.record.session_id, &self.recovery, ACTOR)?;
        }
        Ok(())
    }
}

fn conflict(message: &str) -> LifecycleError {
    LifecycleError::Conflict(message.into())
}
