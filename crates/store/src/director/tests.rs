use std::sync::Barrier;

use fl_core::authority::read_director_setting;
use fl_core::state::{StateConcern, StatePayload, StateScope};
use fl_core::store::{AgentRegistry, Catalog, StateStore};
use tempfile::TempDir;

use super::*;
use crate::any::{AnyStore, open_store};
use crate::{FerroStore, RedbStore};

fn registry_import_area(key: &str, parent: Option<&str>) -> AreaRecord {
    let mut area = AreaRecord::new(key, None, "test", At::from_unix_millis(1), "seed").unwrap();
    area.parent = parent.map(str::to_owned);
    area
}

fn assert_registry_import_tree_error(
    areas: Vec<AreaRecord>,
    setting: &DirectorSetting,
    expected: &str,
) {
    match validate_registry_import_tree(areas, setting).unwrap_err() {
        StoreError::InvalidState(message) => assert_eq!(message, expected),
        error => panic!("expected invalid registry tree, got {error}"),
    }
}

#[test]
fn registry_import_tree_accepts_a_valid_final_snapshot() {
    validate_registry_import_tree(Vec::new(), &DirectorSetting::default()).unwrap();
    let setting = DirectorSetting {
        workspace_node: Some("workspace".to_owned()),
        ..DirectorSetting::default()
    };
    validate_registry_import_tree(
        vec![
            registry_import_area("child", Some("workspace")),
            registry_import_area("workspace", None),
        ],
        &setting,
    )
    .unwrap();
}

#[test]
fn registry_import_tree_rejects_dangling_links_and_cycles() {
    let setting = DirectorSetting::default();
    assert_registry_import_tree_error(
        vec![registry_import_area("a", Some("missing"))],
        &setting,
        "registry import leaves an area with an unknown parent",
    );
    assert_registry_import_tree_error(
        vec![
            registry_import_area("z", Some("missing")),
            registry_import_area("a", Some("b")),
            registry_import_area("b", Some("a")),
        ],
        &setting,
        "registry import leaves an area parent cycle",
    );
}

#[test]
fn registry_import_tree_reuses_a_verified_deep_suffix() {
    let setting = DirectorSetting::default();
    let mut areas: Vec<_> = (0..=70)
        .map(|index| {
            let parent = (index < 70).then(|| format!("area-{:02}", index + 1));
            registry_import_area(&format!("area-{index:02}"), parent.as_deref())
        })
        .collect();
    areas.push(registry_import_area("branch", Some("area-01")));
    validate_registry_import_tree(areas, &setting).unwrap();
}

#[test]
fn registry_import_tree_requires_a_parentless_workspace() {
    let setting = DirectorSetting {
        workspace_node: Some("workspace".to_owned()),
        ..DirectorSetting::default()
    };
    assert_registry_import_tree_error(
        vec![registry_import_area("other", None)],
        &setting,
        "registry import leaves the configured Workspace area missing",
    );
    assert_registry_import_tree_error(
        vec![
            registry_import_area("workspace", Some("other")),
            registry_import_area("other", None),
        ],
        &setting,
        "registry import leaves the configured Workspace area with a parent",
    );
}

fn for_each_engine(run: impl Fn(&AnyStore)) {
    let dir = TempDir::new().unwrap();
    let redb = RedbStore::open(&dir.path().join("test.redb")).unwrap();
    let ferro = FerroStore::open(dir.path().join("test.fls")).unwrap();
    run(&redb.into());
    run(&ferro.into());
}

fn seed_director_areas(store: &AnyStore, at: &At, keys: &[&str]) {
    for key in keys {
        store
            .upsert_area(AreaRecord::new(key, None, "test", at.clone(), "seed").unwrap())
            .unwrap();
    }
}

fn select_workspace(key: &str) -> DirectorEdit {
    DirectorEdit::Setting(
        serde_json::json!({"workspace_node": key})
            .as_object()
            .unwrap()
            .clone(),
    )
}

fn parent_edit(area: &str, parent: &str) -> DirectorEdit {
    DirectorEdit::Parent {
        area: area.into(),
        parent: Some(parent.into()),
        raise_format: true,
    }
}

fn authority_audit(store: &AnyStore, slug: &str) -> fl_core::authority::AuthorityAudit {
    let entry = store
        .get_state_by_key(&StateScope::Workspace, StateConcern::Runtime, slug)
        .unwrap()
        .unwrap();
    let StatePayload::Runtime(runtime) = entry.payload else {
        panic!("authority audit must be runtime state");
    };
    serde_json::from_value(runtime.value).unwrap()
}

fn assert_director_audit_rollback(store: &AnyStore) {
    let at = At::from_unix_millis(10);
    seed_director_areas(store, &at, &["a", "b"]);
    let original_area = store.get_area("b").unwrap().unwrap();
    let original_format = store.format_version().unwrap();
    let original_events = store.registry_events_after(0).unwrap();
    // The actor's length leaves the setting and area records valid and exceeds
    // the runtime value limit only when serialized into the audit entry.
    let actor = "x".repeat(fl_core::state::MAX_BODY_BYTES);
    for edit in [select_workspace("a"), parent_edit("b", "a")] {
        let result = store.edit_director(&edit, at.clone(), &actor);
        assert!(matches!(
            result,
            Err(DirectorEditError::Store(StoreError::InvalidState(message)))
                if message.contains("runtime value")
        ));
        assert_eq!(
            read_director_setting(store).unwrap(),
            DirectorSetting::default()
        );
        assert_eq!(store.get_area("b").unwrap().unwrap(), original_area);
        assert_eq!(store.format_version().unwrap(), original_format);
        assert_eq!(store.registry_events_after(0).unwrap(), original_events);
        assert!(store.state_revisions_after(0).unwrap().is_empty());
    }

    // The same edits now succeed with a valid actor and distinct keys at one timestamp.
    let (change, setting_audit) = store
        .edit_director(&select_workspace("a"), at.clone(), "owner")
        .unwrap();
    let DirectorChange::Setting(setting) = change else {
        panic!("expected setting change");
    };
    assert_eq!(setting.workspace_node.as_deref(), Some("a"));
    assert_eq!(setting_audit, "fl-authority-audit-10-0");
    let setting_audit = authority_audit(store, &setting_audit);
    assert_eq!(
        setting_audit.before["workspace_node"],
        serde_json::Value::Null
    );
    assert_eq!(setting_audit.after["workspace_node"], "a");

    let (change, parent_audit) = store
        .edit_director(&parent_edit("b", "a"), at, "owner")
        .unwrap();
    let DirectorChange::Parent(area) = change else {
        panic!("expected parent change");
    };
    assert_eq!(area.parent.as_deref(), Some("a"));
    assert_eq!(
        store.format_version().unwrap(),
        Some(crate::FORMAT_WITH_AREA_PARENT)
    );
    let events = store.registry_events_after(0).unwrap();
    assert_eq!(events.len(), original_events.len() + 1);
    assert_eq!(
        events.last().unwrap().1.kind,
        fl_core::agent::RegistryEventKind::AreaUpsert(area)
    );

    assert_eq!(parent_audit, "fl-authority-audit-10-1");
    let parent_audit = authority_audit(store, &parent_audit);
    assert_eq!(parent_audit.by, "owner");
    assert_eq!(parent_audit.area.as_deref(), Some("b"));
    assert_eq!(parent_audit.before, serde_json::Value::Null);
    assert_eq!(parent_audit.after, "a");
}

fn race_edits<A: Send, B: Send>(
    first: impl FnOnce() -> A + Send,
    second: impl FnOnce() -> B + Send,
) -> (A, B) {
    let start = Barrier::new(2);
    std::thread::scope(|scope| {
        let start = &start;
        let first = scope.spawn(move || {
            start.wait();
            first()
        });
        let second = scope.spawn(move || {
            start.wait();
            second()
        });
        (first.join().unwrap(), second.join().unwrap())
    })
}

fn assert_director_edit_races(first: &AnyStore, second: &AnyStore) {
    let at = At::from_unix_millis(10);
    seed_director_areas(first, &at, &["a", "b", "c", "d"]);
    let (workspace, parent) = race_edits(
        || first.edit_director(&select_workspace("b"), at.clone(), "workspace-owner"),
        || second.edit_director(&parent_edit("b", "a"), at.clone(), "parent-owner"),
    );

    let setting = read_director_setting(first).unwrap();
    let area = first.get_area("b").unwrap().unwrap();
    let audit = match (workspace, parent) {
        (
            Ok((DirectorChange::Setting(_), audit)),
            Err(DirectorEditError::WorkspaceHasParent(key)),
        ) => {
            assert_eq!(key, "b");
            assert_eq!(setting.workspace_node.as_deref(), Some("b"));
            assert!(area.parent.is_none());
            assert_eq!(authority_audit(first, &audit).by, "workspace-owner");
            audit
        }
        (
            Err(DirectorEditError::WorkspaceHasParent(key)),
            Ok((DirectorChange::Parent(_), audit)),
        ) => {
            assert_eq!(key, "b");
            assert!(setting.workspace_node.is_none());
            assert_eq!(area.parent.as_deref(), Some("a"));
            assert_eq!(authority_audit(first, &audit).by, "parent-owner");
            audit
        }
        results => panic!("one edit should commit and one should reject: {results:?}"),
    };
    assert_eq!(audit, "fl-authority-audit-10-0");
    assert!(
        first
            .get_state_by_key(
                &StateScope::Workspace,
                StateConcern::Runtime,
                "fl-authority-audit-10-1"
            )
            .unwrap()
            .is_none()
    );

    let (c, d) = race_edits(
        || first.edit_director(&parent_edit("c", "d"), at.clone(), "first-owner"),
        || second.edit_director(&parent_edit("d", "c"), at.clone(), "second-owner"),
    );
    let (area, audit) = match (c, d) {
        (Ok(saved), Err(DirectorEditError::ParentLink(ParentLinkError::Cycle { .. })))
        | (Err(DirectorEditError::ParentLink(ParentLinkError::Cycle { .. })), Ok(saved)) => saved,
        results => panic!("one parent link should commit and one should form a cycle: {results:?}"),
    };
    let DirectorChange::Parent(area) = area else {
        panic!("expected parent change");
    };
    let parent = area.parent.as_deref().unwrap();
    assert_eq!(first.get_area(&area.area_key).unwrap(), Some(area.clone()));
    assert!(first.get_area(parent).unwrap().unwrap().parent.is_none());
    assert_eq!(audit, "fl-authority-audit-10-1");
    assert_eq!(
        authority_audit(first, &audit).area.as_deref(),
        Some(area.area_key.as_str())
    );
}

#[test]
fn director_audit_failure_rolls_back_owner_edits_on_both_engines() {
    for_each_engine(assert_director_audit_rollback);
}

#[test]
fn director_owner_edits_validate_in_transaction_on_both_engines() {
    for_each_engine(|store| assert_director_edit_races(store, store));
}

#[test]
fn director_owner_edits_use_remote_ferrostore_transactions() {
    use crate::ferrostore::{FerroStoreServer, default_socket_path_for_store};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("race.fls");
    let _server = FerroStoreServer::bind_unix(
        default_socket_path_for_store(&path),
        FerroStore::open(&path).unwrap(),
    )
    .unwrap();
    let first = open_store(&path).unwrap();
    let second = open_store(&path).unwrap();
    assert!(first.is_remote() && second.is_remote());
    assert_director_edit_races(&first, &second);

    let path = dir.path().join("rollback.fls");
    let _rollback_server = FerroStoreServer::bind_unix(
        default_socket_path_for_store(&path),
        FerroStore::open(&path).unwrap(),
    )
    .unwrap();
    let store = open_store(&path).unwrap();
    assert!(store.is_remote());
    assert_director_audit_rollback(&store);
}

#[test]
fn project_catalog_removals_commit_with_the_area_and_receipt_on_both_engines() {
    use fl_core::store::Tracker;

    for_each_engine(|store| {
        let at = At::from_unix_millis(20);
        seed_director_areas(store, &at, &["leaf"]);
        let area = store.get_area("leaf").unwrap().unwrap();
        let first = store.add_project("/workspace/leaf").unwrap();
        let second = store.add_project("/sibling/leaf").unwrap();
        let catalog = store.list_projects().unwrap();
        let edit = ProjectAreaEdit::Delete {
            key: "leaf",
            before: Some(&area),
            owner: true,
            at: &at,
            by: "owner",
        };
        let operation = store.prepare_project_area_operation().unwrap();
        let bindings = ProjectAreaBindings {
            catalog: Some(&catalog),
            ..Default::default()
        };
        store.set_project_root(&second, "/sibling/other").unwrap();
        assert!(matches!(
            store.edit_project_areas_with_bindings(&edit, Some(&operation), bindings),
            Err(DirectorEditError::ProjectChanged(_))
        ));
        assert_eq!(store.get_area("leaf").unwrap().as_ref(), Some(&area));
        let current = store.get_project(&first).unwrap().unwrap();
        let selection = std::slice::from_ref(&current);
        let bindings = ProjectAreaBindings {
            catalog: Some(selection),
            ..Default::default()
        };
        store
            .edit_project_areas_with_bindings(&edit, Some(&operation), bindings)
            .unwrap();
        assert_eq!(
            store
                .resolve_project_area_operation(&operation, at.clone())
                .unwrap(),
            ProjectAreaResolution::Committed
        );
        assert!(store.get_area("leaf").unwrap().is_none());
        assert!(store.get_project(&first).unwrap().is_none());
        assert_eq!(
            store.get_project(&second).unwrap().unwrap().root,
            "/sibling/other"
        );

        // Data added after preflight cancels all rows and the area in that transaction.
        seed_director_areas(store, &at, &["busy"]);
        let area = store.get_area("busy").unwrap().unwrap();
        let one = store.add_project("/one/busy").unwrap();
        let two = store.add_project("/two/busy").unwrap();
        let catalog = [
            store.get_project(&one).unwrap().unwrap(),
            store.get_project(&two).unwrap().unwrap(),
        ];
        let edit = ProjectAreaEdit::Delete {
            key: "busy",
            before: Some(&area),
            owner: true,
            at: &at,
            by: "owner",
        };
        store.check_project_area_edit(&edit).unwrap();
        store.add_record(&two, "retained").unwrap();
        let operation = store.prepare_project_area_operation().unwrap();
        let bindings = ProjectAreaBindings {
            catalog: Some(&catalog),
            ..Default::default()
        };
        assert!(
            store
                .edit_project_areas_with_bindings(&edit, Some(&operation), bindings)
                .unwrap_err()
                .to_string()
                .contains("records")
        );
        assert_eq!(
            store
                .resolve_project_area_operation(&operation, at)
                .unwrap(),
            ProjectAreaResolution::Cancelled
        );
        assert_eq!(store.get_area("busy").unwrap().as_ref(), Some(&area));
        assert!(store.get_project(&one).unwrap().is_some());
        assert!(store.get_project(&two).unwrap().is_some());
    });
}

#[test]
fn director_edits_can_relink_a_subtree_beyond_64_links_on_both_engines() {
    for_each_engine(|store| {
        let at = At::from_unix_millis(10);
        seed_director_areas(store, &at, &["root", "moved", "new-child"]);
        let descendants = (1..=65)
            .map(|depth| {
                let name = format!("descendant-{depth:02}");
                let parent = if depth == 1 {
                    "moved".to_owned()
                } else {
                    format!("descendant-{:02}", depth - 1)
                };
                registry_import_area(&name, Some(&parent))
            })
            .collect::<Vec<_>>();
        let (leaf, ancestors) = descendants.split_last().unwrap();
        store
            .edit_project_areas(&ProjectAreaEdit::Publish {
                area: leaf,
                before: None,
                ancestors,
                owner_raise_format: Some(true),
            })
            .unwrap();

        let (change, audit) = store
            .edit_director(&parent_edit("moved", "root"), at.clone(), "owner")
            .unwrap();
        let DirectorChange::Parent(moved) = change else {
            panic!("expected parent link change");
        };
        assert_eq!(moved.parent.as_deref(), Some("root"));
        assert_eq!(authority_audit(store, &audit).after, "root");
        store
            .edit_director(
                &parent_edit("new-child", &leaf.area_key),
                at.clone(),
                "owner",
            )
            .unwrap();

        let rows = store.list_areas().unwrap();
        let areas: BTreeMap<_, _> = rows
            .into_iter()
            .map(|area| (area.area_key.clone(), area))
            .collect();
        let chain = fl_core::authority::complete_parent_chain(&areas, &areas["new-child"]).unwrap();
        assert_eq!(chain.len(), 67);
        assert_eq!(chain.first().copied(), Some(leaf.area_key.as_str()));
        assert_eq!(chain.last().copied(), Some("root"));
        let events = store.registry_events_after(0).unwrap();
        let revisions = store.state_revisions_after(0).unwrap();
        assert!(matches!(
            store.edit_director(&parent_edit("root", &leaf.area_key), at, "owner"),
            Err(DirectorEditError::ParentLink(ParentLinkError::Cycle { .. }))
        ));
        assert_eq!(store.get_area("root").unwrap().unwrap().parent, None);
        assert_eq!(store.registry_events_after(0).unwrap(), events);
        assert_eq!(store.state_revisions_after(0).unwrap(), revisions);
    });
}

#[test]
fn project_link_plan_rolls_back_ancestors_events_and_format_when_any_audit_fails() {
    for_each_engine(|store| {
        let at = At::from_unix_millis(10);
        seed_director_areas(store, &at, &["root"]);
        let mut ancestor = AreaRecord::new("middle", None, "test", at.clone(), "owner").unwrap();
        ancestor.parent = Some("root".into());
        let mut child = AreaRecord::new("leaf", None, "test", at, "owner").unwrap();
        child.parent = Some("middle".into());
        child.by = "x".repeat(fl_core::state::MAX_BODY_BYTES);
        let format = store.format_version().unwrap();
        let events = store.registry_events_after(0).unwrap();

        let edit = ProjectAreaEdit::Publish {
            area: &child,
            before: None,
            ancestors: &[ancestor],
            owner_raise_format: Some(true),
        };
        assert!(matches!(
            store.edit_project_areas(&edit),
            Err(DirectorEditError::Store(StoreError::InvalidState(message)))
                if message.contains("runtime value")
        ));
        assert!(store.get_area("middle").unwrap().is_none());
        assert!(store.get_area("leaf").unwrap().is_none());
        assert_eq!(store.format_version().unwrap(), format);
        assert_eq!(store.registry_events_after(0).unwrap(), events);
        assert!(store.state_revisions_after(0).unwrap().is_empty());
    });
}

#[test]
fn project_removal_and_owner_edits_cannot_leave_dangling_authority_on_either_engine() {
    for_each_engine(|store| {
        let at = At::from_unix_millis(10);
        seed_director_areas(store, &at, &["a", "b", "c"]);
        for picked in ["a", "b"] {
            let before = store.get_area(picked).unwrap().unwrap();
            let delete = ProjectAreaEdit::Delete {
                key: picked,
                before: Some(&before),
                owner: false,
                at: &at,
                by: "owner",
            };
            let (delete, change) = race_edits(
                || store.edit_project_areas(&delete),
                || match picked {
                    "a" => store.edit_director(&select_workspace("a"), at.clone(), "owner"),
                    _ => store.edit_director(&parent_edit("c", "b"), at.clone(), "owner"),
                },
            );
            assert_ne!(delete.is_ok(), change.is_ok(), "{delete:?}; {change:?}");
            assert_eq!(store.get_area(picked).unwrap().is_some(), change.is_ok());
        }
    });
}

#[test]
fn project_removal_refuses_agents_registered_after_its_preflight() {
    use fl_core::agent::{AgentRole, RegisterAgentArgs};

    for_each_engine(|store| {
        let at = At::from_unix_millis(10);
        seed_director_areas(store, &at, &["leaf", "other"]);
        let leaf = store.get_area("leaf").unwrap().unwrap();
        let delete = ProjectAreaEdit::Delete {
            key: "leaf",
            before: Some(&leaf),
            owner: true,
            at: &at,
            by: "owner",
        };
        store.check_project_area_edit(&delete).unwrap();
        for (name, project, extra_areas) in [
            ("Principal", "leaf", vec![]),
            ("Extra", "other", vec!["leaf".into()]),
        ] {
            store
                .register_agent(RegisterAgentArgs {
                    display_name: name.into(),
                    email: None,
                    project: project.into(),
                    role: AgentRole::Assistant,
                    extra_areas,
                    create_area: false,
                    replace: false,
                    at: at.clone(),
                    by: "test".into(),
                })
                .unwrap();
        }
        let events = store.registry_events_after(0).unwrap();
        assert!(matches!(
            store.edit_project_areas(&delete),
            Err(DirectorEditError::ProjectHasAgents(agents)) if agents == ["Extra", "Principal"]
        ));
        assert_eq!(store.get_area("leaf").unwrap(), Some(leaf));
        assert_eq!(store.registry_events_after(0).unwrap(), events);
    });
}

#[test]
fn project_removal_revalidates_legacy_aliases_and_exact_bindings_in_the_transaction() {
    use fl_core::agent::{AgentRole, RegisterAgentArgs, RegistryEvent, RegistryEventKind};

    for_each_engine(|store| {
        let at = At::from_unix_millis(10);
        seed_director_areas(store, &at, &["leaf", "other"]);
        let mut leaf = store.get_area("leaf").unwrap().unwrap();
        leaf.name = "Notes".into();
        store.upsert_area(leaf.clone()).unwrap();
        let edit = ProjectAreaEdit::Delete {
            key: "leaf",
            before: Some(&leaf),
            owner: true,
            at: &at,
            by: "owner",
        };
        store.check_project_area_edit(&edit).unwrap();

        let mut agent = store
            .register_agent(RegisterAgentArgs {
                display_name: "Legacy".into(),
                email: None,
                project: "other".into(),
                role: AgentRole::Assistant,
                extra_areas: vec![],
                create_area: false,
                replace: false,
                at: at.clone(),
                by: "test".into(),
            })
            .unwrap();
        agent.extra_areas = vec!["notes".into()];
        let mut other = store.get_area("other").unwrap().unwrap();
        other.name = leaf.name.clone();
        store.upsert_area(other).unwrap();
        store
            .import_registry_events(&[RegistryEvent {
                event_id: fl_core::ids::seq_iri(1),
                at: at.clone(),
                by: "legacy-fixture".into(),
                kind: RegistryEventKind::AgentUpsert(agent),
            }])
            .unwrap();

        let events = store.registry_events_after(0).unwrap();
        assert!(matches!(
            store.edit_project_areas(&edit),
            Err(DirectorEditError::ProjectAmbiguousAssignment(_))
        ));
        assert_eq!(store.get_area("leaf").unwrap().as_ref(), Some(&leaf));
        assert_eq!(store.registry_events_after(0).unwrap(), events);
        assert!(store.get_area("notes").unwrap().is_none());
        let held = store.add_project("/workspace/Notes").unwrap();
        store.edit_project_areas(&edit).unwrap();
        assert!(store.get_area("leaf").unwrap().is_none());

        store.upsert_area(leaf.clone()).unwrap();
        store.check_project_area_edit(&edit).unwrap();
        store.set_project_root(&held, "/workspace/renamed").unwrap();
        assert!(matches!(
            store.edit_project_areas(&edit),
            Err(DirectorEditError::ProjectAmbiguousAssignment(_))
        ));
        assert_eq!(store.get_area("leaf").unwrap().as_ref(), Some(&leaf));

        let operation = store.prepare_project_area_operation().unwrap();
        store
            .edit_project_areas_with_bindings(
                &edit,
                Some(&operation),
                ProjectAreaBindings {
                    slugs: &["Notes".into()],
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(store.get_area("leaf").unwrap().is_none());
        assert_eq!(
            store.agent_by_name("legacy").unwrap().unwrap().extra_areas,
            ["notes"]
        );
    });
}

#[test]
fn project_area_cancellation_fences_delayed_writes_after_a_later_receipt() {
    for_each_engine(|store| {
        let at = At::from_unix_millis(10);
        let one = AreaRecord::new("one", None, "test", at.clone(), "owner").unwrap();
        let two = AreaRecord::new("two", None, "test", at.clone(), "owner").unwrap();
        let publish = |area| ProjectAreaEdit::Publish {
            area,
            before: None,
            ancestors: &[],
            owner_raise_format: None,
        };

        let cancelled = store.prepare_project_area_operation().unwrap();
        assert_eq!(
            store
                .resolve_project_area_operation(&cancelled, at.clone())
                .unwrap(),
            ProjectAreaResolution::Cancelled,
        );
        assert!(
            store
                .edit_project_areas_with_receipt(&publish(&one), &cancelled)
                .is_err()
        );

        let committed = store.prepare_project_area_operation().unwrap();
        store
            .edit_project_areas_with_receipt(&publish(&two), &committed)
            .unwrap();
        assert_eq!(
            store
                .resolve_project_area_operation(&committed, at)
                .unwrap(),
            ProjectAreaResolution::Committed,
        );
        assert!(
            store
                .edit_project_areas_with_receipt(&publish(&one), &cancelled)
                .is_err()
        );
        assert_eq!(store.get_area("one").unwrap(), None);
        assert_eq!(store.get_area("two").unwrap(), Some(two));
    });
}
