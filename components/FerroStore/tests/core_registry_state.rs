//! Exercise the standalone public store across real close/reopen boundaries.

use fl_core::agent::{AreaRecord, RegistryEvent, RegistryEventKind};
use fl_core::at::At;
use fl_core::ids::{RevisionId, seq_iri};
use fl_core::state::{
    MergeMode, RuntimeEntry, SensitivityPatch, StateConcern, StatePayload, StateScope,
    UpsertStateArgs,
};
use fl_core::store::{AgentRegistry, StateStore, StoreError};
use fl_store::{AnyStore, BackendKind, StoreOptions, open_store_with};

const ENGINES: [BackendKind; 2] = [BackendKind::Redb, BackendKind::Ferro];

fn fixture(backend: BackendKind) -> (tempfile::TempDir, impl Fn() -> AnyStore) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.redb");
    let options = StoreOptions {
        backend: Some(backend),
        ..Default::default()
    };
    (dir, move || open_store_with(&path, &options).unwrap())
}

fn at(ms: u64) -> At {
    At::from_unix_millis(ms)
}

fn area(key: &str, parent: Option<&str>) -> AreaRecord {
    let mut area = AreaRecord::new(key, None, "purpose", at(1), "owner").unwrap();
    area.parent = parent.map(str::to_owned);
    area
}

#[test]
fn registry_format_tracks_only_committed_events_and_never_falls() {
    for backend in ENGINES {
        let (_dir, open) = fixture(backend);
        let store = open();
        let initial = store.format_version().unwrap();
        assert!(!store.delete_area("absent", at(1), "owner").unwrap());
        store.import_registry_events(&[]).unwrap();
        assert_eq!(store.format_version().unwrap(), initial);
        store.upsert_area(area("old", None)).unwrap();
        let flat = Some(if backend == BackendKind::Redb { 6 } else { 8 });
        assert_eq!(store.format_version().unwrap(), flat);
        assert!(store.delete_area("old", at(2), "owner").unwrap());
        drop(store);

        let store = open();
        assert_eq!(store.format_version().unwrap(), Some(9));
        store.upsert_area(area("child", Some("root"))).unwrap();
        store.upsert_area(area("child", None)).unwrap();
        assert!(store.delete_area("child", at(3), "owner").unwrap());
        let events: Vec<_> = store
            .registry_events_after(0)
            .unwrap()
            .into_iter()
            .map(|(_, event)| event)
            .collect();
        drop(store);
        assert_eq!(open().format_version().unwrap(), Some(10));

        for ordinary in [false, true] {
            let (_dir, reopen) = fixture(backend);
            let target = reopen();
            // Even a deletion with no corresponding live row must version the log.
            if ordinary {
                assert!(
                    target
                        .import_ordinary_registry_events(&events[1..2])
                        .unwrap()
                        .deferred_event_ids
                        .is_empty()
                );
            } else {
                target.import_registry_events(&events[1..2]).unwrap();
            }
            assert_eq!(target.format_version().unwrap(), Some(9));
            // The first newly accepted event is flat. The later parent sets the floor.
            target.import_registry_events(&events).unwrap();
            assert_eq!(target.format_version().unwrap(), Some(10));
            target.import_registry_events(&events).unwrap();
            drop(target);
            let target = reopen();
            assert_eq!(target.format_version().unwrap(), Some(10));
            assert_eq!(target.registry_events_after(0).unwrap().len(), events.len());
        }
    }
}

#[test]
fn parent_and_delete_survive_reopen_and_replay() {
    for backend in ENGINES {
        let (_dir, open) = fixture(backend);
        let store = open();
        let parent = store.upsert_area(area("root", None)).unwrap();
        let child = store.upsert_area(area("child", Some(" ROOT "))).unwrap();
        assert_eq!(child.parent.as_deref(), Some("root"));
        drop(store);

        let store = open();
        assert_eq!(store.get_area("CHILD").unwrap(), Some(child.clone()));
        for invalid in [" CHILD ", "bad/key"] {
            assert!(matches!(
                store.upsert_area(area("child", Some(invalid))),
                Err(StoreError::InvalidState(_))
            ));
        }
        assert!(matches!(
            store.delete_area("bad/key", at(2), "owner"),
            Err(StoreError::InvalidState(_))
        ));
        assert_eq!(store.get_area("child").unwrap(), Some(child));
        assert!(store.delete_area("CHILD", at(3), "owner").unwrap());
        assert!(!store.delete_area("child", at(4), "owner").unwrap());
        let log = store.registry_events_after(0).unwrap();
        assert_eq!(log.len(), 3);
        let (seq, deletion) = &log[2];
        assert_eq!(*seq, 3);
        assert_eq!(deletion.at, at(3));
        assert_eq!(deletion.by, "owner");
        assert_eq!(
            deletion.kind,
            RegistryEventKind::AreaDelete {
                area_key: "child".into()
            }
        );
        drop(store);

        let store = open();
        assert_eq!(store.list_areas().unwrap(), vec![parent]);
        let events: Vec<_> = log.iter().map(|(_, ev)| ev.clone()).collect();
        store.import_registry_events(&events).unwrap();
        assert_eq!(store.registry_events_after(0).unwrap(), log);
        let replacement = store.upsert_area(area("child", None)).unwrap();
        store.import_registry_events(&events).unwrap();
        assert_eq!(store.get_area("child").unwrap(), Some(replacement));
        assert_eq!(store.registry_events_after(*seq).unwrap().len(), 1);
    }
}

#[test]
fn import_preserves_order_defers_parent_changes_and_rolls_back_a_failed_batch() {
    for backend in ENGINES {
        let (_dir, open) = fixture(backend);
        let store = open();
        let event = |id, kind| RegistryEvent {
            event_id: seq_iri(id),
            at: at(1),
            by: "peer".into(),
            kind,
        };
        let upsert = event(
            1,
            RegistryEventKind::AreaUpsert(area("child", Some(" ROOT "))),
        );
        let delete = event(
            2,
            RegistryEventKind::AreaDelete {
                area_key: "child".into(),
            },
        );
        let events = [upsert.clone(), delete.clone()];
        let initial = store.format_version().unwrap();
        let report = store.import_ordinary_registry_events(&events).unwrap();
        assert_eq!(
            report.deferred_event_ids,
            [upsert.event_id.clone(), delete.event_id.clone()]
        );
        assert!(store.registry_events_after(0).unwrap().is_empty());
        assert_eq!(store.format_version().unwrap(), initial);
        for first in &events {
            let invalid = event(3, RegistryEventKind::AreaUpsert(area("bad", Some("bad"))));
            assert!(matches!(
                store.import_registry_events(&[first.clone(), invalid]),
                Err(StoreError::InvalidState(_))
            ));
            assert_eq!(store.format_version().unwrap(), initial);
            assert!(store.registry_events_after(0).unwrap().is_empty());
            assert!(store.list_areas().unwrap().is_empty());
        }
        store
            .import_registry_events(std::slice::from_ref(&upsert))
            .unwrap();
        assert_eq!(store.format_version().unwrap(), Some(10));
        assert_eq!(
            store.get_area("child").unwrap().unwrap().parent.as_deref(),
            Some("root")
        );
        let mut changed = upsert.clone();
        changed.by = "changed".into();
        assert!(matches!(
            store.import_registry_events(&[delete.clone(), changed]),
            Err(StoreError::Tampered { .. })
        ));
        assert!(store.get_area("child").unwrap().is_some());
        store.import_registry_events(&events).unwrap();
        drop(store);

        let store = open();
        assert!(store.get_area("child").unwrap().is_none());
        assert_eq!(store.format_version().unwrap(), Some(10));
        assert_eq!(
            store.registry_events_after(0).unwrap(),
            [(1, upsert), (2, delete)]
        );
    }
}

fn runtime(value: u64) -> UpsertStateArgs {
    UpsertStateArgs {
        scope: StateScope::Workspace,
        slug: "key".into(),
        sensitivity: SensitivityPatch::Inherit,
        payload: StatePayload::Runtime(RuntimeEntry {
            value: value.into(),
            merge_mode: MergeMode::Conflict,
        }),
        at: at(value),
        by: "owner".into(),
    }
}

fn check_mixed_case_project_key(backend: BackendKind) {
    let (_dir, open) = fixture(backend);
    let scope = StateScope::Project("Demo".into());
    let args = |value| UpsertStateArgs {
        scope: scope.clone(),
        ..runtime(value)
    };
    let initial = open().upsert_state(args(1)).unwrap();

    let store = open();
    let saved = store
        .get_state_by_key(&scope, StateConcern::Runtime, "key")
        .unwrap()
        .unwrap();
    assert_eq!(saved.scope, StateScope::Project("demo".into()));
    let updated = store
        .upsert_state_if_current(args(2), Some(&initial.head_revision))
        .unwrap()
        .unwrap();
    assert_eq!(updated.id, initial.id);
    assert_ne!(updated.head_revision, initial.head_revision);
    drop(store);

    let store = open();
    assert!(
        !store
            .delete_state_if_current(&scope, StateConcern::Runtime, "key", &initial.head_revision)
            .unwrap()
    );
    assert!(
        store
            .delete_state_if_current(&scope, StateConcern::Runtime, "key", &updated.head_revision)
            .unwrap()
    );
    assert!(store.get_state(&initial.id).unwrap().is_none());
    assert!(
        !store
            .delete_state_by_key(&scope, StateConcern::Runtime, "key")
            .unwrap()
    );
}

#[test]
fn redb_mixed_case_project_key_survives_reopen() {
    check_mixed_case_project_key(BackendKind::Redb);
}

#[test]
fn ferro_mixed_case_project_key_survives_reopen() {
    check_mixed_case_project_key(BackendKind::Ferro);
}

#[test]
fn only_one_concurrent_writer_can_replace_the_same_revision() {
    for backend in ENGINES {
        let (_dir, open) = fixture(backend);
        let store = open();
        let initial = store.upsert_state(runtime(1)).unwrap();
        let start = std::sync::Barrier::new(2);
        let results = std::thread::scope(|threads| {
            let (start, store, head) = (&start, &store, &initial.head_revision);
            let writers = [2, 3].map(|value| {
                threads.spawn(move || {
                    start.wait();
                    store
                        .upsert_state_if_current(runtime(value), Some(head))
                        .unwrap()
                })
            });
            writers.map(|writer| writer.join().unwrap())
        });
        let winners: Vec<_> = results.into_iter().flatten().collect();
        assert_eq!(winners.len(), 1);
        drop(store);
        let store = open();
        assert_eq!(
            store.get_state(&initial.id).unwrap().as_ref(),
            winners.first()
        );
        let history = store.state_revisions(&initial.id).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].parent_revisions, [initial.head_revision]);
    }
}

#[test]
fn delete_clears_the_live_entry_and_conflict_but_keeps_replay_history() {
    let scope = StateScope::Workspace;
    let concern = StateConcern::Runtime;
    for backend in ENGINES {
        let (_dir, open) = fixture(backend);
        let store = open();
        let initial = store
            .upsert_state_if_current(runtime(1), None)
            .unwrap()
            .unwrap();
        let current = store
            .upsert_state_if_current(runtime(2), Some(&initial.head_revision))
            .unwrap()
            .unwrap();
        assert!(
            store
                .upsert_state_if_current(runtime(3), Some(&initial.head_revision))
                .unwrap()
                .is_none()
        );
        let mut other = store.state_revisions(&current.id).unwrap().pop().unwrap();
        other.revision_id = RevisionId(seq_iri(10));
        other.payload = runtime(3).payload;
        store.import_state_revisions(&[other], at(4)).unwrap();
        let history = store.state_revisions(&current.id).unwrap();
        let log = store.state_revisions_after(0).unwrap();
        assert_eq!(history.len(), 3);
        assert!(
            !store
                .delete_state_if_current(&scope, concern, "key", &initial.head_revision)
                .unwrap()
        );
        assert!(matches!(
            store.delete_state_by_key(&scope, concern, "bad/key"),
            Err(StoreError::InvalidState(_))
        ));
        assert_eq!(store.list_conflicts().unwrap().len(), 1);
        assert_eq!(store.get_state(&current.id).unwrap(), Some(current.clone()));
        assert!(store.delete_state_by_key(&scope, concern, "KEY").unwrap());
        assert!(!store.delete_state_by_key(&scope, concern, "key").unwrap());
        drop(store);

        let store = open();
        store.import_state_revisions(&history, at(5)).unwrap();
        assert_eq!(store.state_revisions_after(0).unwrap(), log);
        assert_eq!(store.state_revisions(&current.id).unwrap(), history);
        assert!(store.list_conflicts().unwrap().is_empty());
        assert!(store.get_state(&current.id).unwrap().is_none());
        assert!(
            store
                .get_state_by_key(&scope, concern, "key")
                .unwrap()
                .is_none()
        );
        let replacement = store.upsert_state(runtime(6)).unwrap();
        assert_ne!(replacement.id, current.id);
        assert!(
            !store
                .delete_state_if_current(&scope, concern, "key", &current.head_revision)
                .unwrap()
        );
        assert!(
            store
                .delete_state_if_current(&scope, concern, "key", &replacement.head_revision)
                .unwrap()
        );
    }
}
