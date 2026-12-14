use fl_core::agent::{AgentRole, AreaRecord, RegisterAgentArgs};
use fl_core::authority::AUTHORITY_AUDIT_PREFIX;
use fl_core::mem::MemStore;
use fl_core::state::{StateConcern, StatePayload, StateScope};
use fl_core::store::{AgentRegistry, StateStore};

use super::*;
use crate::{AnyStore, BackendKind, FORMAT_WITH_AREA_PARENT, StoreOptions, open_store_with};

fn for_each_engine(test: impl Fn(&AnyStore)) {
    for engine in [BackendKind::Redb, BackendKind::Ferro] {
        let directory = tempfile::tempdir().unwrap();
        let options = StoreOptions {
            backend: Some(engine),
            ..StoreOptions::default()
        };
        let store = open_store_with(&directory.path().join("workspace.redb"), &options).unwrap();
        test(&store);
    }
}

fn event(n: u64, kind: RegistryEventKind) -> RegistryEvent {
    RegistryEvent {
        event_id: Iri::parse(&format!("urn:uuid:00000000-0000-4000-8000-{n:012}")).unwrap(),
        at: At::from_unix_millis(n),
        by: "source-author".into(),
        kind,
    }
}

fn area(n: u64, name: &str, parent: Option<&str>) -> RegistryEvent {
    let mut area =
        AreaRecord::new(name, None, "test", At::from_unix_millis(n), "source-author").unwrap();
    area.parent = parent.map(str::to_owned);
    event(n, RegistryEventKind::AreaUpsert(area))
}

fn import(events: &[RegistryEvent], raise_format: bool) -> OwnerRegistryImport<'_> {
    OwnerRegistryImport {
        events,
        source_id: "owner-registry",
        tip_oid: "0123456789abcdef0123456789abcdef01234567",
        by: "authenticated-owner",
        at: At::from_unix_millis(20),
        raise_format,
    }
}

fn audits(store: &AnyStore) -> Vec<AuthorityAudit> {
    store
        .list_state(Some(&StateScope::Workspace), Some(StateConcern::Runtime))
        .unwrap()
        .into_iter()
        .filter(|entry| entry.slug.starts_with(AUTHORITY_AUDIT_PREFIX))
        .map(|entry| {
            let StatePayload::Runtime(runtime) = entry.payload else {
                panic!("expected runtime audit")
            };
            serde_json::from_value(runtime.value).unwrap()
        })
        .collect()
}

#[test]
fn owner_import_checks_format_audits_and_replays_exactly_once() {
    for_each_engine(|store| {
        let events = [area(1, "child", Some("parent")), area(2, "parent", None)];
        let format = store.format_version().unwrap();
        assert!(matches!(
            store.import_owner_git_registry(&import(&events, false)),
            Err(StoreError::InvalidState(message)) if message == FORMAT_CONSENT_REQUIRED
        ));
        assert_eq!(store.format_version().unwrap(), format);
        assert!(store.registry_events_after(0).unwrap().is_empty());
        assert!(audits(store).is_empty());

        assert_eq!(
            store
                .import_owner_git_registry(&import(&events, true))
                .unwrap(),
            2
        );
        assert_eq!(
            store.format_version().unwrap(),
            Some(FORMAT_WITH_AREA_PARENT)
        );
        assert_eq!(
            store.get_area("child").unwrap().unwrap().parent.as_deref(),
            Some("parent")
        );
        assert_eq!(
            store
                .import_owner_git_registry(&import(&events, false))
                .unwrap(),
            0
        );
        let audits = audits(store);
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].by, "authenticated-owner");
        assert_eq!(audits[0].change, "registry_git_import");
        assert_eq!(audits[0].after["applied_events"], 2);
        assert_eq!(store.registry_events_after(0).unwrap().len(), 2);
    });
}

#[test]
fn invalid_owner_tree_rolls_back_registry_and_format() {
    for_each_engine(|store| {
        let format = store.format_version().unwrap();
        let events = [
            area(1, "child", Some("parent")),
            area(2, "parent", Some("child")),
        ];
        assert!(matches!(
            store.import_owner_git_registry(&import(&events, true)),
            Err(StoreError::InvalidState(_))
        ));
        assert_eq!(store.format_version().unwrap(), format);
        assert!(store.list_areas().unwrap().is_empty());
        assert!(store.registry_events_after(0).unwrap().is_empty());
        assert!(audits(store).is_empty());
    });
}

#[test]
fn owner_import_accepts_a_deep_tree_and_rolls_back_invalid_appends() {
    for_each_engine(|store| {
        let events = (0..=70)
            .rev()
            .map(|depth| {
                let parent = (depth > 0).then(|| format!("level-{:02}", depth - 1));
                area(71 - depth, &format!("level-{depth:02}"), parent.as_deref())
            })
            .collect::<Vec<_>>();
        assert_eq!(
            store
                .import_owner_git_registry(&import(&events, true))
                .unwrap(),
            events.len()
        );
        assert_eq!(
            store
                .get_area("level-70")
                .unwrap()
                .unwrap()
                .parent
                .as_deref(),
            Some("level-69")
        );
        let areas = store.list_areas().unwrap();
        let format = store.format_version().unwrap();
        let saved_events = store.registry_events_after(0).unwrap();
        let saved_audits = audits(store);
        for (parent, expected) in [
            ("level-70", "registry import leaves an area parent cycle"),
            (
                "missing",
                "registry import leaves an area with an unknown parent",
            ),
        ] {
            let append = [
                area(72, "extra", Some("level-70")),
                area(73, "level-00", Some(parent)),
            ];
            assert!(matches!(
                store.import_owner_git_registry(&import(&append, false)),
                Err(StoreError::InvalidState(message)) if message == expected
            ));
            assert_eq!(store.list_areas().unwrap(), areas);
            assert_eq!(store.format_version().unwrap(), format);
            assert_eq!(store.registry_events_after(0).unwrap(), saved_events);
            assert_eq!(audits(store), saved_audits);
        }
    });
}

#[test]
fn owner_import_refuses_out_of_order_known_authority_changes() {
    for_each_engine(|store| {
        let origin = MemStore::default();
        let supervisor = origin
            .register_agent(RegisterAgentArgs {
                display_name: "example".into(),
                project: "parent".into(),
                role: AgentRole::Director,
                email: None,
                extra_areas: vec![],
                replace: false,
                create_area: true,
                at: At::from_unix_millis(3),
                by: "source-author".into(),
            })
            .unwrap();
        let mut member = supervisor.clone();
        member.role = AgentRole::Assistant;
        let clear = area(2, "child", None);
        let demote = event(4, RegistryEventKind::AgentUpsert(member));
        store
            .import_ordinary_registry_events(&[clear.clone(), demote.clone()])
            .unwrap();

        let mut normalized_link = area(1, "child", Some("parent"));
        let RegistryEventKind::AreaUpsert(link) = &mut normalized_link.kind else {
            unreachable!("area fixture")
        };
        link.area_key.clear();
        for events in [
            vec![area(5, "parent", None), normalized_link, clear],
            vec![event(3, RegistryEventKind::AgentUpsert(supervisor)), demote],
        ] {
            assert!(matches!(
                store.import_owner_git_registry(&import(&events, true)),
                Err(StoreError::InvalidState(message)) if message == EVENT_ORDER_CONFLICT
            ));
        }
        assert!(store.get_area("parent").unwrap().is_none());
        assert_eq!(store.get_area("child").unwrap().unwrap().parent, None);
        assert_eq!(
            store.agent_by_name("example").unwrap().unwrap().role,
            AgentRole::Assistant
        );
        assert_eq!(store.registry_events_after(0).unwrap().len(), 2);
        assert!(audits(store).is_empty());
    });
}

#[test]
fn owner_import_fences_a_known_lead_appointments_implicit_retirement() {
    for_each_engine(|store| {
        let origin = MemStore::default();
        let register = |name: &str| {
            origin
                .register_agent(RegisterAgentArgs {
                    display_name: name.into(),
                    project: "project".into(),
                    role: AgentRole::Lead,
                    email: None,
                    extra_areas: vec![],
                    replace: true,
                    create_area: true,
                    at: At::from_unix_millis(1),
                    by: "source-author".into(),
                })
                .unwrap()
        };
        let earlier = register("earlier");
        let later = register("later");
        let retire = event(
            3,
            RegistryEventKind::AgentRetire {
                id: later.id.clone(),
            },
        );
        let appoint_later = event(2, RegistryEventKind::AgentUpsert(later));
        store
            .import_registry_events(&[appoint_later.clone(), retire.clone()])
            .unwrap();

        let events = [
            event(1, RegistryEventKind::AgentUpsert(earlier)),
            appoint_later,
            retire,
        ];
        assert!(matches!(
            store.import_owner_git_registry(&import(&events, true)),
            Err(StoreError::InvalidState(message)) if message == EVENT_ORDER_CONFLICT
        ));
        assert!(store.agent_by_name("earlier").unwrap().is_none());
        assert_eq!(
            store.agent_by_name("later").unwrap().unwrap().status,
            AgentStatus::Retired
        );
        assert!(audits(store).is_empty());
    });
}
