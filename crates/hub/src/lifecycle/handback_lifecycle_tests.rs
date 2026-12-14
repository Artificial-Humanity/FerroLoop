use super::*;
use serde_json::json;

const PREDECESSOR: &str = "10000000-0000-4000-8000-000000000001";
const SUCCESSOR: &str = "10000000-0000-4000-8000-000000000002";
const NEXT_THREAD: &str = "10000000-0000-4000-8000-000000000003";

fn request(home: &Path, agent: &AgentRecord) -> SpinUpRequest {
    SpinUpRequest {
        persona: agent.name_key.clone(),
        project: agent.project.clone(),
        role: role_label_of(&agent.role),
        vendor: "codex".into(),
        cwd: Some(home.display().to_string()),
        ..Default::default()
    }
}

// Persist the state immediately after durable release, with or without final publication.
pub(crate) fn seed_released_handback(
    store: &fl_store::AnyStore,
    home: &Path,
    agent: &AgentRecord,
    published: bool,
) -> HostedSessionRecord {
    let env = LifecycleEnv::new(Some(home));
    let spun = spin_up(store, &env, &request(home, agent), "owner", Caller::Owner).unwrap();
    let mut record = get_hosted_session_by_id(store, &spun.session_id)
        .unwrap()
        .unwrap();
    let generation = record.hydration_generation.take().unwrap();
    record.status = STATUS_DECOMMISSIONED.into();
    record.vendor_session_id = Some(PREDECESSOR.into());
    record.tombstone_ids = vec![PREDECESSOR.into()];
    record.supervisor_transfer = true;
    persist_hosted_session(store, &record, "fixture").unwrap();
    let recovery = HostedRespawnState {
        handback: Some(
            serde_json::from_value(json!({
                "generation": generation,
                "predecessor": PREDECESSOR,
                "successor": SUCCESSOR,
                "successor_route": VendorRoute::codex(SUCCESSOR.into(), Some(home.into())),
                "assignment": agent.id,
                "predecessor_route": VendorRoute::codex(PREDECESSOR.into(), Some(home.into())),
                "primary": env.route_files().primary(),
                "runtime_released": true,
                "published": published
            }))
            .unwrap(),
        ),
        ..Default::default()
    };
    save_hosted_respawn_state(store, &record.session_id, &recovery, "fixture").unwrap();
    fl_wire::identity::ensure_decommissioned_session_id(Some(home), PREDECESSOR).unwrap();
    record
}

#[test]
fn repeated_teardown_and_later_supervisor_launch_keep_the_handback_fence() {
    let home = tempfile::tempdir().unwrap();
    let store = fl_store::AnyStore::in_memory();
    let env = LifecycleEnv::new(Some(home.path()));
    let agent = store
        .register_agent(RegisterAgentArgs {
            display_name: "Ada".into(),
            email: Some("ada@example.org".into()),
            project: "ferroloop".into(),
            role: AgentRole::Lead,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: stamp::now(),
            by: "owner".into(),
        })
        .unwrap();
    let released = seed_released_handback(&store, home.path(), &agent, true);
    let id = released.session_id;
    let receipt_only = load_hosted_respawn_state(&store, &id).unwrap();
    let archived_generation = receipt_only.handback.as_ref().unwrap().generation();

    let teardown = || {
        let target = SessionTarget::resolve(&store, &id, None).unwrap();
        teardown_session(&store, &env, &target, "owner", Caller::Owner, |_| {}).unwrap();
    };
    teardown();
    teardown();

    let respin = || {
        spin_up(
            &store,
            &env,
            &request(home.path(), &agent),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        get_hosted_session_by_id(&store, &id).unwrap().unwrap()
    };
    let assert_fenced = || {
        assert!(
            fl_wire::identity::load_decommissioned_session_ids(Some(home.path()))
                .contains(PREDECESSOR)
        );
        assert!(fence_hydration_register(&store, "ada", Some(archived_generation)).is_err());
        assert_eq!(
            load_hosted_respawn_state(&store, &id).unwrap(),
            receipt_only
        );
    };
    let mut next = respin();
    assert_fenced();
    let next_generation = next.hydration_generation.as_deref().unwrap();
    assert!(next_generation > archived_generation);

    // A later launch is already archived by its teardown and still has allocation
    // and backoff data to discard. Its ordinary tombstone may be released on respin.
    let daemon = launch_versions::DaemonEvidence::capture(
        fl_core::vendor_adapter::VendorDaemonLaunchEvidence {
            config_home: home.path().into(),
            socket: home.path().join("unused.sock"),
            socket_identity: None,
            peer_pid: None,
        },
    );
    let recovery = HostedRespawnState {
        transfer: Some(
            serde_json::from_value(json!({
                "generation": next_generation,
                "thread": NEXT_THREAD,
                "daemon": daemon,
                "cleanup": "thread_archived",
                "assignment": agent.id,
                "prior_routes": {}
            }))
            .unwrap(),
        ),
        respawn_timestamps_ms: vec![1],
        next_allowed_at_ms: Some(2),
        ..receipt_only.clone()
    };
    next.supervisor_transfer = true;
    next.vendor_session_id = Some(NEXT_THREAD.into());
    persist_hosted_session(&store, &next, "fixture").unwrap();
    save_hosted_respawn_state(&store, &id, &recovery, "fixture").unwrap();

    teardown();
    assert_fenced();
    assert!(
        fl_wire::identity::load_decommissioned_session_ids(Some(home.path())).contains(NEXT_THREAD)
    );
    respin();
    assert_fenced();
    assert!(
        !fl_wire::identity::load_decommissioned_session_ids(Some(home.path()))
            .contains(NEXT_THREAD)
    );
}
