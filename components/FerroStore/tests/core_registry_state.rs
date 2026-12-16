//! Exercise the standalone public store across real close/reopen boundaries.

use fl_core::agent::{AreaRecord, RegistryEvent, RegistryEventKind};
use fl_core::at::At;
use fl_core::authority::{DIRECTOR_SETTING_SLUG, authority_runtime_args};
use fl_core::ids::{RevisionId, StateId, seq_iri};
use fl_core::state::{
    MemoryBasis, MemoryCategory, MemoryEntry, MemoryLifecycle, MergeMode, RuntimeEntry,
    SensitivityPatch, StateConcern, StateError, StatePayload, StateRevision, StateScope,
    UpsertStateArgs,
};
use fl_core::store::{AgentRegistry, StateStore, StoreError};
use fl_store::{AnyStore, BackendKind, FerroStore, StoreOptions, open_store_with, physical_path};

const ENGINES: [BackendKind; 2] = [BackendKind::Redb, BackendKind::Ferro];
const PEERS: [(BackendKind, BackendKind); 2] = [
    (BackendKind::Redb, BackendKind::Ferro),
    (BackendKind::Ferro, BackendKind::Redb),
];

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

fn project(scope: &str, value: u64) -> UpsertStateArgs {
    UpsertStateArgs {
        scope: StateScope::Project(scope.into()),
        ..runtime(value)
    }
}

// Reproduce the old physical index independently of how upsert spells new keys.
fn move_project_key(dir: &tempfile::TempDir, backend: BackendKind, from: &str, to: &str) {
    rewrite_project_key(dir, backend, from, to, None);
}

fn rewrite_project_key(
    dir: &tempfile::TempDir,
    backend: BackendKind,
    from: &str,
    to: &str,
    alias: Option<&StateId>,
) {
    let path = physical_path(&dir.path().join("store.redb"), backend);
    let from = format!("project:{from}");
    let to = format!("project:{to}");
    match backend {
        BackendKind::Redb => {
            let db = redb::Database::open(path).unwrap();
            let tx = db.begin_write().unwrap();
            {
                let mut keys = tx
                    .open_table(redb::TableDefinition::<(&str, &str, &str), &str>::new(
                        "state_keys",
                    ))
                    .unwrap();
                let id = keys
                    .remove((from.as_str(), "runtime", "key"))
                    .unwrap()
                    .unwrap()
                    .value()
                    .to_owned();
                let target = alias.map_or(id.as_str(), |id| id.as_str());
                assert!(
                    keys.insert((to.as_str(), "runtime", "key"), target)
                        .unwrap()
                        .is_none()
                );
            }
            tx.commit().unwrap();
        }
        BackendKind::Ferro => {
            let store = FerroStore::open(path).unwrap();
            let from = format!("{from}\x1fruntime\x1fkey");
            let to = format!("{to}\x1fruntime\x1fkey");
            let id = store.get_doc("state_keys", &from).unwrap().unwrap();
            let id = alias.map_or(id, |id| serde_json::json!(id.as_str()));
            assert!(store.get_doc("state_keys", &to).unwrap().is_none());
            store.delete_doc("state_keys", &from).unwrap();
            store.put_doc("state_keys", &to, &id).unwrap();
        }
    }
}

#[test]
fn legacy_project_scope_key_keeps_its_id_and_history() -> Result<(), StoreError> {
    for backend in ENGINES {
        let (dir, open) = fixture(backend);
        let initial = open().upsert_state(project("Demo", 1))?;
        let log = open().state_revisions_after(0)?;
        move_project_key(&dir, backend, "demo", "Demo");
        let store = open();
        for name in ["Demo", "demo", "dEMo"] {
            let args = project(name, 2);
            assert_eq!(
                store
                    .get_state_by_key(&args.scope, initial.concern, "key")?
                    .as_ref(),
                Some(&initial)
            );
            assert!(store.upsert_state_if_current(args, None)?.is_none());
        }
        assert_eq!(store.state_revisions_after(0)?, log);
        let current = store
            .upsert_state_if_current(project("dEMo", 3), Some(&initial.head_revision))?
            .unwrap();
        assert_eq!(current.id, initial.id);
        drop(store);

        // A successful update must leave just the canonical index. Move it
        // back once more to exercise deletion of a legacy key directly.
        move_project_key(&dir, backend, "demo", "Demo");
        let store = open();
        let delete =
            |head| store.delete_state_if_current(&initial.scope, initial.concern, "key", head);
        assert!(!delete(&initial.head_revision)?);
        assert!(delete(&current.head_revision)?);
        drop(store);
        let store = open();
        assert!(store.list_state(None, None)?.is_empty());
        let history = store.state_revisions_after(0)?;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0], log[0]);
        assert_eq!(history[1].1.parent_revisions, [initial.head_revision]);
        assert!(
            store
                .upsert_state_if_current(project("Demo", 4), None)?
                .is_some()
        );
    }
    Ok(())
}

#[test]
fn imported_project_scope_uses_the_existing_legacy_key() -> Result<(), StoreError> {
    for backend in ENGINES {
        let (dir, open) = fixture(backend);
        let initial = open().upsert_state(project("demo", 1))?;
        let mut next = open().state_revisions(&initial.id)?.remove(0);
        next.scope = StateScope::Project("DEmo".into());
        next.parent_revisions = vec![next.revision_id];
        next.revision_id = RevisionId(seq_iri(12));
        next.payload = runtime(2).payload;
        move_project_key(&dir, backend, "demo", "Demo");
        for _ in 0..2 {
            open().import_state_revisions(std::slice::from_ref(&next), at(3))?;
        }
        let store = open();
        let saved = store
            .get_state_by_key(&initial.scope, initial.concern, "key")?
            .unwrap();
        assert_eq!(saved.id, initial.id);
        assert_eq!(saved.head_revision, next.revision_id);
        assert_eq!(store.state_revisions_after(0)?.len(), 2);
        assert!(
            store
                .upsert_state_if_current(project("Demo", 4), Some(&next.revision_id))?
                .is_some()
        );
    }
    Ok(())
}

#[test]
fn import_through_a_legacy_alias_updates_only_its_live_primary() -> Result<(), StoreError> {
    for backend in ENGINES {
        let (dir, open) = fixture(backend);
        let old = open().upsert_state(project("demo", 1))?;
        let mut next = open().state_revisions(&old.id)?.remove(0);
        next.entry_id = StateId(seq_iri(14));
        next.parent_revisions = vec![next.revision_id];
        next.revision_id = RevisionId(seq_iri(15));
        open().import_state_revisions(std::slice::from_ref(&next), at(2))?;
        let history = open().state_revisions_after(0)?;
        rewrite_project_key(&dir, backend, "demo", "Demo", Some(&old.id));

        let primary = next.entry_id.clone();
        next.entry_id = old.id.clone();
        next.parent_revisions = vec![next.revision_id];
        next.revision_id = RevisionId(seq_iri(16));
        next.payload = runtime(3).payload;
        let mut other = next.clone();
        other.entry_id = StateId(seq_iri(17));
        assert!(matches!(
            open().import_state_revisions(&[other], at(4)),
            Err(StoreError::Tampered { .. })
        ));
        assert_eq!(open().state_revisions_after(0)?, history);
        open().import_state_revisions(std::slice::from_ref(&next), at(4))?;

        let store = open();
        let saved = store
            .get_state_by_key(&old.scope, old.concern, "key")?
            .unwrap();
        assert_eq!(saved.id, primary);
        assert_eq!(saved.head_revision, next.revision_id);
        assert_eq!(store.get_state(&old.id)?, Some(saved));
        let log = store.state_revisions_after(0)?;
        assert_eq!(log.len(), 3);
        assert_eq!(&log[..2], history);
        assert_eq!(log[2].1, next);
        assert_eq!(store.state_revisions(&primary)?.last(), Some(&next));
        let (_peer_dir, peer) = fixture(backend);
        peer().import_state_revisions(&export(&store, 0)?, at(5))?;
        assert_eq!(peer().state_revisions_after(0)?, log);
    }
    Ok(())
}

#[test]
fn import_validates_the_slug_before_indexing() -> Result<(), StoreError> {
    for backend in ENGINES {
        let (_source_dir, source) = fixture(backend);
        let initial = source().upsert_state(project("demo", 1))?;
        let mut rev = source().state_revisions(&initial.id)?.remove(0);
        rev.scope = StateScope::Project("Demo".into());
        rev.slug = "KEY".into();
        let (_dir, open) = fixture(backend);
        open().import_state_revisions(std::slice::from_ref(&rev), at(2))?;

        let store = open();
        assert!(
            store
                .upsert_state_if_current(project("demo", 3), None)?
                .is_none()
        );
        assert_eq!(store.list_state(None, None)?, [initial]);
        store.import_state_revisions(std::slice::from_ref(&rev), at(4))?;
        let log = store.state_revisions_after(0)?;
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].1.slug, "KEY");
        rev.slug = "key".into();
        assert!(matches!(
            store.import_state_revisions(std::slice::from_ref(&rev), at(5)),
            Err(StoreError::Tampered { .. })
        ));
        rev.slug = "other".into();
        assert!(matches!(
            store.import_state_revisions(std::slice::from_ref(&rev), at(5)),
            Err(StoreError::Tampered { .. })
        ));
        rev.revision_id = RevisionId(seq_iri(18));
        rev.slug = "invalid slug".into();
        assert!(matches!(
            store.import_state_revisions(&[rev], at(6)),
            Err(StoreError::InvalidState(_))
        ));
        assert_eq!(store.state_revisions_after(0)?, log);
    }
    Ok(())
}

#[test]
fn replay_rejects_a_change_only_in_slug_case() -> Result<(), StoreError> {
    for backend in ENGINES {
        let (_dir, open) = fixture(backend);
        let entry = open().upsert_state(runtime(1))?;
        let original = open().state_revisions(&entry.id)?.remove(0);
        open().import_state_revisions(std::slice::from_ref(&original), at(2))?;
        let mut changed = original.clone();
        changed.slug = "KEY".into();
        assert!(matches!(
            open().import_state_revisions(&[changed], at(3)),
            Err(StoreError::Tampered { .. })
        ));
        assert_eq!(open().state_revisions_after(0)?, [(1, original)]);
    }
    Ok(())
}

// Older imports used the input slug for all three rows. Seed that layout
// independently of the current import path, then reopen through AnyStore.
fn legacy_slug(
    backend: BackendKind,
    args: UpsertStateArgs,
    keep_canonical_key: bool,
) -> Result<(tempfile::TempDir, impl Fn() -> AnyStore, StateRevision), StoreError> {
    let (dir, open) = fixture(backend);
    let wire = args.scope.as_wire();
    let mut entry = open().upsert_state(args)?;
    let slug = entry.slug.clone();
    let upper = slug.to_ascii_uppercase();
    let mut rev = open().state_revisions(&entry.id)?.remove(0);
    if !keep_canonical_key {
        entry.slug = upper.clone();
        rev.slug = entry.slug.clone();
    }
    let canonical = entry.scope.as_wire();
    let id = entry.id.as_str();
    let path = physical_path(&dir.path().join("store.redb"), backend);
    match backend {
        BackendKind::Redb => {
            let db = redb::Database::open(path).unwrap();
            let tx = db.begin_write().unwrap();
            {
                let mut keys = tx
                    .open_table(redb::TableDefinition::<(&str, &str, &str), &str>::new(
                        "state_keys",
                    ))
                    .unwrap();
                if !keep_canonical_key {
                    keys.remove((canonical.as_str(), "runtime", slug.as_str()))
                        .unwrap()
                        .unwrap();
                }
                keys.insert((wire.as_str(), "runtime", upper.as_str()), id)
                    .unwrap();
                tx.open_table(redb::TableDefinition::<&str, &str>::new("state_entries"))
                    .unwrap()
                    .insert(id, serde_json::to_string(&entry).unwrap().as_str())
                    .unwrap();
                tx.open_table(redb::TableDefinition::<u64, &str>::new("state_revisions"))
                    .unwrap()
                    .insert(1, serde_json::to_string(&rev).unwrap().as_str())
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        BackendKind::Ferro => {
            let store = FerroStore::open(path)?;
            if !keep_canonical_key {
                store.delete_doc("state_keys", &format!("{canonical}\x1fruntime\x1f{slug}"))?;
            }
            store.put_doc(
                "state_keys",
                &format!("{wire}\x1fruntime\x1f{upper}"),
                &serde_json::json!(id),
            )?;
            store.put_doc("state_entries", id, &serde_json::json!(entry))?;
            store.put_doc("state_revisions", "1", &serde_json::json!(rev))?;
        }
    }
    Ok((dir, open, rev))
}

#[test]
fn local_write_migrates_legacy_slug_once() -> Result<(), StoreError> {
    for backend in ENGINES {
        let (_dir, open, original) = legacy_slug(backend, runtime(1), false)?;
        let store = open();
        for slug in ["key", "KeY", "KEY"] {
            let entry = store
                .get_state_by_key(&original.scope, original.concern, slug)?
                .unwrap();
            assert_eq!(entry.id, original.entry_id);
        }
        assert!(store.upsert_state_if_current(runtime(2), None)?.is_none());
        let updated = store
            .upsert_state_if_current(runtime(2), Some(&original.revision_id))?
            .unwrap();
        assert_eq!(updated.id, original.entry_id);
        assert_eq!(updated.slug, "key");
        drop(store);

        let history = open().state_revisions(&updated.id)?;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0], original);
        assert_eq!(history[1].parent_revisions, [original.revision_id]);
        assert!(open().delete_state_if_current(
            &updated.scope,
            updated.concern,
            "KEY",
            &updated.head_revision
        )?);
        assert!(open().upsert_state_if_current(runtime(3), None)?.is_some());
    }
    Ok(())
}

fn check_legacy_slug_import(backend: BackendKind, relocate: bool) -> Result<(), StoreError> {
    let (_dir, open, original) = legacy_slug(backend, project("Demo", 1), false)?;
    let mut next = original.clone();
    next.revision_id = RevisionId(seq_iri(19));
    next.payload = runtime(2).payload;
    if relocate {
        next.entry_id = StateId(seq_iri(20));
        next.slug = "key".into();
    } else {
        next.parent_revisions = vec![original.revision_id.clone()];
    }
    // A later bad replay must roll back the key migration and any relocation.
    let mut changed = original.clone();
    changed.slug = "key".into();
    let before = open().list_state(None, None)?;
    assert!(matches!(
        open().import_state_revisions(&[next.clone(), changed.clone()], at(3)),
        Err(StoreError::Tampered { .. })
    ));
    assert_eq!(open().list_state(None, None)?, before);
    assert_eq!(open().state_revisions_after(0)?, [(1, original.clone())]);
    assert!(open().list_conflicts()?.is_empty());
    assert_eq!(
        open().get_state(&original.entry_id)?.unwrap().id,
        original.entry_id
    );

    open().import_state_revisions(std::slice::from_ref(&next), at(3))?;
    let store = open();
    let saved = store
        .get_state_by_key(&original.scope, original.concern, "kEY")?
        .unwrap();
    assert_eq!(saved.id, next.entry_id);
    assert_eq!(saved.slug, "key");
    assert_eq!(store.get_state(&original.entry_id)?.as_ref(), Some(&saved));
    assert_eq!(store.list_state(None, None)?, std::slice::from_ref(&saved));
    let history = [original.clone(), next.clone()];
    store.import_state_revisions(&history, at(4))?;
    assert_eq!(store.state_revisions(&original.entry_id)?, history);
    assert_eq!(
        store.state_revisions_after(0)?,
        [(1, original.clone()), (2, next.clone())]
    );
    assert!(matches!(
        store.import_state_revisions(&[changed], at(4)),
        Err(StoreError::Tampered { .. })
    ));
    if relocate {
        assert_eq!(store.list_conflicts()?.len(), 1);
        let resolved =
            store.resolve_conflict(&original.entry_id, &original.revision_id, at(5), "owner")?;
        assert_eq!(resolved.slug, "key");
        assert_eq!(resolved.id, next.entry_id);
    } else {
        assert_eq!(saved.head_revision, next.revision_id);
        assert!(
            store
                .upsert_state_if_current(project("demo", 5), Some(&saved.head_revision))?
                .is_some()
        );
    }
    Ok(())
}

#[test]
fn legacy_slug_accepts_the_next_revision() -> Result<(), StoreError> {
    for backend in ENGINES {
        check_legacy_slug_import(backend, false)?;
    }
    Ok(())
}

#[test]
fn legacy_slug_collision_keeps_alias_and_original_log() -> Result<(), StoreError> {
    for backend in ENGINES {
        check_legacy_slug_import(backend, true)?;
    }
    Ok(())
}

fn export(store: &AnyStore, after: u64) -> Result<Vec<StateRevision>, StoreError> {
    Ok(store
        .state_revisions_after(after)?
        .into_iter()
        .map(|(_, rev)| rev)
        .collect())
}

#[test]
fn full_replay_leaves_installed_aliases_in_place() -> Result<(), StoreError> {
    let sync = |source: &AnyStore, peer: &AnyStore| {
        peer.import_state_revisions(&export(source, 0)?, at(3))
    };
    for (local, remote) in PEERS {
        let (_dir, open) = fixture(local);
        let (_peer_dir, open_peer) = fixture(remote);
        let store = open();
        let peer = open_peer();
        let old = store.upsert_state(runtime(1))?;
        let primary = peer.upsert_state(runtime(2))?;
        sync(&peer, &store)?;
        assert_eq!(store.get_state(&old.id)?.unwrap().id, primary.id);
        sync(&store, &peer)?;
        // The old root is unseen here. The subsequent replay cannot move it.
        assert_eq!(
            peer.get_state(&primary.id)?.unwrap().id,
            old.id,
            "{local:?} export"
        );
        assert_eq!(peer.get_state(&old.id)?.unwrap().id, old.id);
        sync(&peer, &store)?;
        sync(&store, &peer)?;
        assert_eq!(store.get_state(&old.id)?.unwrap().id, primary.id);
        assert_eq!(peer.get_state(&primary.id)?.unwrap().id, old.id);
        let history = store.state_revisions(&primary.id)?;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].entry_id, old.id);
        assert_eq!(peer.state_revisions(&primary.id)?.len(), 2);
    }
    Ok(())
}

#[test]
fn relay_import_keeps_legacy_collision_order_with_or_without_replays() -> Result<(), StoreError> {
    for (relay_backend, peer_backend) in PEERS {
        let (_origin_dir, open_origin) = fixture(peer_backend);
        let (_relay_dir, open_relay) = fixture(relay_backend);
        let origin = open_origin();
        let relay = open_relay();

        let first = origin.upsert_state(runtime(1))?;
        let first_revision = export(&origin, 0)?.remove(0);
        relay.upsert_state(UpsertStateArgs {
            slug: "unrelated".into(),
            ..runtime(3)
        })?;
        let second = relay.upsert_state(runtime(2))?;
        let prefix = relay.state_revisions_after(0)?;
        let second_revision = &prefix[1].1;

        origin.import_state_revisions(std::slice::from_ref(second_revision), at(4))?;
        assert_eq!(origin.get_state(&first.id)?.unwrap().id, second.id);
        relay.import_state_revisions(&export(&origin, 0)?, at(5))?;
        assert_eq!(relay.get_state(&second.id)?.unwrap().id, first.id);
        assert_eq!(&relay.state_revisions_after(0)?[..prefix.len()], prefix);

        let full = [&prefix[0].1, second_revision, &first_revision];
        assert!(first_revision.parent_revisions.is_empty());
        for (seed, expected) in [(&first_revision, &second.id), (second_revision, &first.id)] {
            for consumed in 0..=prefix.len() {
                let (_peer_dir, open_peer) = fixture(peer_backend);
                let peer = open_peer();
                peer.import_state_revisions(std::slice::from_ref(seed), at(4))?;
                let received: Vec<_> = full[..consumed].iter().copied().cloned().collect();
                peer.import_state_revisions(&received, at(5))?;
                let cursor = prefix[..consumed].last().map_or(0, |(seq, _)| *seq);
                let batch = export(&relay, cursor)?;
                assert!(batch.iter().eq(full[consumed..].iter().copied()));
                peer.import_state_revisions(&batch, at(6))?;
                let logged = peer.state_revisions_after(0)?;
                // Once both roots are known, replaying the full export leaves
                // the alias installed by the first unseen collision in place.
                peer.import_state_revisions(&batch, at(7))?;
                peer.import_state_revisions(&export(&relay, 0)?, at(8))?;
                assert_eq!(peer.state_revisions_after(0)?, logged);
                for id in [&first.id, &second.id] {
                    assert_eq!(
                        &peer.get_state(id)?.unwrap().id,
                        expected,
                        "{peer_backend:?}, seed {}, relay cursor {cursor}",
                        seed.entry_id,
                    );
                }
            }
        }
    }
    Ok(())
}

#[test]
fn overlapping_export_rejects_unverified_replays() -> Result<(), StoreError> {
    for (local, remote) in PEERS {
        let (_dir, open) = fixture(local);
        let (_peer_dir, open_peer) = fixture(remote);
        let (_other_dir, other) = fixture(remote);
        let store = open();
        let old = store.upsert_state(runtime(1))?;
        let original = export(&store, 0)?;
        open_peer().import_state_revisions(&original, at(2))?;

        let primary = other().upsert_state(runtime(3))?;
        store.import_state_revisions(&export(&other(), 0)?, at(4))?;
        let overlap = export(&store, 0)?;
        assert_eq!(&overlap[..original.len()], original);
        let mut projected = overlap[0].clone();
        projected.entry_id = primary.id.clone();
        let mut forged = overlap.clone();
        forged[0].entry_id = StateId(seq_iri(31));
        let mut changed = overlap.clone();
        changed[0].slug.make_ascii_uppercase();
        for invalid in [std::slice::from_ref(&projected), &forged, &changed] {
            assert!(matches!(
                open_peer().import_state_revisions(invalid, at(5)),
                Err(StoreError::Tampered { id, .. }) if id == old.head_revision.0
            ));
            let peer = open_peer();
            assert_eq!(peer.get_state(&old.id)?, Some(old.clone()));
            assert_eq!(export(&peer, 0)?, original);
            assert!(peer.list_conflicts()?.is_empty());
        }
        open_peer().import_state_revisions(&overlap, at(6))?;
        let peer = open_peer();
        peer.import_state_revisions(&overlap, at(7))?;
        // The replay leaves relocation to the unseen, same-key revision.
        assert_eq!(peer.get_state(&old.id)?.unwrap().id, primary.id);
        assert_eq!(peer.get_state(&primary.id)?.unwrap().id, primary.id);
        assert_eq!(peer.state_revisions(&primary.id)?[0], original[0]);
        assert_eq!(export(&peer, 0)?, overlap);
        assert_eq!(peer.list_conflicts()?.len(), 1);
    }
    Ok(())
}

fn memory(slug: &str, body: &str) -> UpsertStateArgs {
    UpsertStateArgs {
        slug: slug.into(),
        payload: StatePayload::Memory(MemoryEntry {
            category: MemoryCategory::Rule,
            basis: MemoryBasis::Ruling,
            lifecycle: MemoryLifecycle::Active,
            superseded_by: None,
            pinned: false,
            summary: slug.into(),
            body: body.into(),
        }),
        ..runtime(1)
    }
}

fn memory_payload(rev: &mut StateRevision) -> &mut MemoryEntry {
    let StatePayload::Memory(memory) = &mut rev.payload else {
        panic!("expected a memory revision")
    };
    memory
}

fn supersede(store: &AnyStore, slug: &str, target: &StateId) -> Result<(), StoreError> {
    store.retire_memory(
        &StateScope::Workspace,
        slug,
        MemoryLifecycle::Superseded,
        Some(target.clone()),
        at(3),
        "owner",
    )?;
    Ok(())
}

fn linked_memories(store: &AnyStore) -> Result<(StateId, StateId), StoreError> {
    let old = store.upsert_state(memory("target", "local"))?;
    // The same ID is literal text in the body and a reference in superseded_by.
    let dependent = store.upsert_state(memory("dependent", old.id.as_str()))?;
    supersede(store, &dependent.slug, &old.id)?;
    Ok((old.id, dependent.id))
}

#[test]
fn memory_links_resolve_through_a_chain_of_relocations() -> Result<(), StoreError> {
    for (local, remote) in PEERS {
        let (_origin_dir, open_origin) = fixture(remote);
        let (_middle_dir, open_middle) = fixture(remote);
        let (_peer_dir, open_peer) = fixture(local);
        let origin = open_origin();
        let middle_store = open_middle();
        let peer = open_peer();

        let old = origin.upsert_state(memory("target", "old"))?;
        let old_revision = origin.state_revisions(&old.id)?.remove(0);
        let middle = middle_store.upsert_state(memory("target", "middle"))?;
        let middle_revision = middle_store.state_revisions(&middle.id)?.remove(0);
        origin.import_state_revisions(std::slice::from_ref(&middle_revision), at(2))?;
        assert_eq!(origin.get_state(&old.id)?.unwrap().id, middle.id);
        let primary = peer.upsert_state(memory("target", "live"))?;
        let primary_revision = peer.state_revisions(&primary.id)?.remove(0);
        origin.import_state_revisions(std::slice::from_ref(&primary_revision), at(3))?;
        assert_eq!(origin.get_state(&old.id)?.unwrap().id, primary.id);
        assert_eq!(origin.get_state(&middle.id)?.unwrap().id, primary.id);

        let mut links = Vec::new();
        for (slug, target) in [("link-old", &old.id), ("link-middle", &middle.id)] {
            let dependent = origin.upsert_state(memory(slug, "details"))?;
            supersede(&origin, slug, target)?;
            let revisions = origin.state_revisions(&dependent.id)?;
            let StatePayload::Memory(link) = &revisions[1].payload else {
                panic!("expected a memory link");
            };
            assert_eq!(link.superseded_by.as_ref(), Some(target));
            links.extend(revisions);
        }

        drop(peer);
        for (batch, expected) in [
            (
                [
                    links.clone(),
                    vec![
                        old_revision.clone(),
                        middle_revision.clone(),
                        primary_revision.clone(),
                    ],
                ]
                .concat(),
                &middle.id,
            ),
            (export(&origin, 0)?, &middle.id),
            (
                [
                    vec![primary_revision.clone()],
                    links.clone(),
                    vec![middle_revision, old_revision],
                ]
                .concat(),
                &old.id,
            ),
        ] {
            let (_reader_dir, open_reader) = fixture(local);
            let peer = open_reader();
            peer.import_state_revisions(std::slice::from_ref(&primary_revision), at(4))?;
            peer.import_state_revisions(&batch, at(5))?;
            for id in [&old.id, &middle.id, &primary.id] {
                assert_eq!(&peer.get_state(id)?.unwrap().id, expected);
            }
            for link in links.as_chunks::<2>().0 {
                assert_eq!(
                    peer.get_state(&link[1].entry_id)?.unwrap().payload,
                    link[1].payload
                );
                assert_eq!(peer.state_revisions(&link[1].entry_id)?, link);
            }
            let expected: Vec<_> = std::iter::once(&primary_revision)
                .chain(batch.iter().filter(|rev| **rev != primary_revision))
                .cloned()
                .collect();
            assert_eq!(export(&peer, 0)?, expected);
        }
    }
    Ok(())
}

#[test]
fn memory_self_links_through_incoming_aliases_roll_back() -> Result<(), StoreError> {
    for (local, remote) in PEERS {
        let (_origin_dir, open_origin) = fixture(remote);
        let (_peer_dir, open_peer) = fixture(local);
        let origin = open_origin();
        let peer = open_peer();
        let old = origin.upsert_state(memory("target", "old"))?;
        let primary = peer.upsert_state(memory("target", "live"))?;
        let retained = export(&peer, 0)?;
        let mut self_link = retained[0].clone();
        self_link.revision_id = RevisionId(seq_iri(60));
        self_link.parent_revisions = vec![primary.head_revision.clone()];
        let payload = memory_payload(&mut self_link);
        payload.lifecycle = MemoryLifecycle::Superseded;
        payload.superseded_by = Some(old.id.clone());
        let original = export(&origin, 0)?;

        for batch in [
            [vec![self_link.clone()], original.clone(), retained.clone()].concat(),
            [retained.clone(), original, vec![self_link]].concat(),
        ] {
            assert!(matches!(
                peer.import_state_revisions(&batch, at(4)),
                Err(StoreError::InvalidState(detail))
                    if detail == StateError::SelfSupersede(old.id.clone()).to_string()
            ));
            assert!(matches!(
                peer.get_state(&old.id),
                Err(StoreError::NotOwned { id, .. }) if id == old.id.0
            ));
            assert_eq!(peer.get_state(&primary.id)?, Some(primary.clone()));
            assert_eq!(export(&peer, 0)?, retained);
        }
    }
    Ok(())
}

// The integrated test starts this executable to get bytes from the standalone
// package. Both packages are named fl-store and are built separately.
#[test]
#[ignore = "invoked by the integrated State interoperability test"]
fn write_state_overlap_fixture() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::path::PathBuf::from(std::env::var_os("FERROSTORE_STATE_FIXTURE_DIR").unwrap());
    for ((local, remote), file) in PEERS.into_iter().zip(["redb.json", "ferro.json"]) {
        let (_local_dir, open) = fixture(local);
        let (_remote_dir, other) = fixture(remote);
        linked_memories(&open())?;
        let before = open().state_revisions_after(0)?;
        other().upsert_state(memory("target", "remote"))?;
        open().import_state_revisions(&export(&other(), 0)?, at(4))?;
        let after = open().state_revisions_after(0)?;
        let output = std::fs::File::create(dir.join(file))?;
        serde_json::to_writer(output, &[before, after])?;
    }
    Ok(())
}

#[test]
fn relocated_memory_references_round_trip_without_rewriting_history() -> Result<(), StoreError> {
    for (local, remote) in PEERS {
        let (_dir, open) = fixture(local);
        let (_peer_dir, open_peer) = fixture(remote);
        let store = open();
        let peer = open_peer();
        let (_, dependent) = linked_memories(&store)?;
        let history = store.state_revisions(&dependent)?;
        let primary = peer.upsert_state(memory("target", "peer"))?;
        store.import_state_revisions(&export(&peer, 0)?, at(3))?;
        peer.import_state_revisions(&export(&store, 0)?, at(4))?;
        assert_eq!(peer.state_revisions(&dependent)?, history);
        assert_eq!(export(&store, 2)?[0], history[1]);
        store.import_state_revisions(&export(&peer, 0)?, at(5))?;
        assert_eq!(store.state_revisions(&dependent)?, history);

        // Older standalone senders projected the same live target on replay.
        let mut projected = history.clone();
        memory_payload(&mut projected[1]).superseded_by = Some(primary.id.clone());
        peer.import_state_revisions(&projected, at(6))?;
        assert_eq!(peer.state_revisions(&dependent)?, history);
        let other = store.upsert_state(memory("other", "unrelated"))?;
        let mut changed = projected[1].clone();
        memory_payload(&mut changed).superseded_by = Some(other.id);
        assert!(matches!(
            store.import_state_revisions(&[changed], at(6)),
            Err(StoreError::Tampered { .. })
        ));
        memory_payload(&mut projected[1]).body = primary.id.to_string();
        assert!(matches!(
            store.import_state_revisions(&projected, at(6)),
            Err(StoreError::Tampered { .. })
        ));
        assert_eq!(store.state_revisions(&dependent)?, history);
    }
    Ok(())
}

#[test]
fn memory_alias_and_live_id_name_the_same_replacement() -> Result<(), StoreError> {
    for backend in ENGINES {
        let (_dir, open) = fixture(backend);
        let store = open();
        let old = store.upsert_state(memory("target", "local"))?;
        let mut next = store.state_revisions(&old.id)?.remove(0);
        next.entry_id = StateId(seq_iri(33));
        next.parent_revisions = vec![next.revision_id];
        next.revision_id = RevisionId(seq_iri(34));
        store.import_state_revisions(std::slice::from_ref(&next), at(2))?;
        let dependent = store.upsert_state(memory("dependent", "details"))?;
        for (id, equivalent) in [(&next.entry_id, &old.id), (&old.id, &next.entry_id)] {
            assert!(matches!(
                supersede(&store, &old.slug, id),
                Err(StoreError::InvalidState(_))
            ));
            supersede(&store, &dependent.slug, id)?;
            let mut logged = store.state_revisions(&dependent.id)?.pop().unwrap();
            assert_eq!(memory_payload(&mut logged).superseded_by.as_ref(), Some(id));
            assert_eq!(export(&store, 0)?.last(), Some(&logged));
            memory_payload(&mut logged).superseded_by = Some(equivalent.clone());
            store.import_state_revisions(&[logged], at(4))?;
        }
    }
    Ok(())
}

#[test]
fn deleted_generations_round_trip_without_rewriting_history() -> Result<(), StoreError> {
    for (local, remote) in PEERS {
        let (_dir, open) = fixture(local);
        let (_peer_dir, open_peer) = fixture(remote);
        let store = open();
        let (old, dependent) = linked_memories(&store)?;
        assert!(store.delete_state_by_key(
            &StateScope::Workspace,
            StateConcern::Memory,
            "target"
        )?);
        let replacement = store.upsert_state(memory("target", "new"))?;
        let original = export(&store, 0)?;
        drop(store);

        open_peer().import_state_revisions(&original, at(4))?;
        let returned = export(&open_peer(), 0)?;
        assert_eq!(returned, original);
        let store = open();
        for invalid in [StateId(seq_iri(41)), dependent] {
            let mut changed = returned.clone();
            changed[0].entry_id = invalid;
            assert!(matches!(
                store.import_state_revisions(&changed, at(5)),
                Err(StoreError::Tampered { id, .. }) if id == original[0].revision_id.0
            ));
        }
        store.import_state_revisions(&returned, at(6))?;
        let mut projected = returned;
        projected[0].entry_id = replacement.id.clone();
        memory_payload(&mut projected[2]).superseded_by = Some(replacement.id.clone());
        store.import_state_revisions(&projected, at(7))?;
        assert_eq!(export(&store, 0)?, original);
        assert!(store.get_state(&old)?.is_none());
        assert_eq!(store.list_state(None, None)?.len(), 2);
        assert_eq!(
            store.get_state(&replacement.id)?.as_ref(),
            Some(&replacement)
        );
        assert!(store.list_conflicts()?.is_empty());
    }
    Ok(())
}

#[test]
fn replay_cannot_use_a_fresh_row_as_proof_of_a_deleted_generation() -> Result<(), StoreError> {
    for backend in ENGINES {
        let (_dir, open) = fixture(backend);
        let store = open();
        let old = store.upsert_state(runtime(1))?;
        assert!(store.delete_state_by_key(&old.scope, old.concern, &old.slug)?);
        let original = export(&store, 0)?;
        let mut replay = original[0].clone();
        replay.entry_id = StateId(seq_iri(45));
        let mut fresh = replay.clone();
        fresh.revision_id = RevisionId(seq_iri(46));
        assert!(matches!(
            store.import_state_revisions(&[fresh, replay], at(2)),
            Err(StoreError::Tampered { id, .. }) if id == old.head_revision.0
        ));
        assert_eq!(export(&store, 0)?, original);
        assert!(store.list_state(None, None)?.is_empty());
    }
    Ok(())
}

#[test]
fn deleted_id_rejects_a_different_key_and_rolls_back_the_batch() -> Result<(), StoreError> {
    for (local, remote) in PEERS {
        let (_dir, open) = fixture(local);
        let (_peer_dir, open_peer) = fixture(remote);
        let old = open().upsert_state(runtime(1))?;
        assert!(open().delete_state_by_key(&old.scope, old.concern, &old.slug)?);
        let original = export(&open(), 0)?;
        let mut next = original[0].clone();
        next.parent_revisions = vec![next.revision_id];
        next.revision_id = RevisionId(seq_iri(42));
        let mut other_scope = next.clone();
        other_scope.scope = StateScope::Project("demo".into());
        let mut other_concern = next.clone();
        other_concern.concern = StateConcern::Memory;
        other_concern.payload = memory("key", "rule").payload;
        next.slug = "other".into();
        for wrong_key in [other_scope, other_concern, next.clone()] {
            assert!(matches!(
                open().import_state_revisions(&[wrong_key], at(2)),
                Err(StoreError::Tampered { id, .. }) if id == old.id.0
            ));
        }
        // A collision with an earlier row must not relocate that row onto the deleted ID.
        let mut prefix = next.clone();
        prefix.entry_id = StateId(seq_iri(43));
        prefix.revision_id = RevisionId(seq_iri(44));
        prefix.parent_revisions.clear();
        assert!(matches!(
            open().import_state_revisions(&[prefix, next.clone()], at(2)),
            Err(StoreError::Tampered { id, .. }) if id == old.id.0
        ));
        assert!(open().list_state(None, None)?.is_empty());
        assert_eq!(export(&open(), 0)?, original);
        next.slug = "KEY".into();
        open().import_state_revisions(&[next], at(3))?;
        open_peer().import_state_revisions(&export(&open(), 0)?, at(4))?;
        assert_eq!(open_peer().get_state(&old.id)?, open().get_state(&old.id)?);
    }
    Ok(())
}

#[test]
fn overlapping_memory_export_resolves_new_and_replayed_targets() -> Result<(), StoreError> {
    for (local, remote) in PEERS {
        let (_dir, open) = fixture(local);
        let (_other_dir, other) = fixture(remote);
        let store = open();
        let (old, dependent) = linked_memories(&store)?;
        let original = export(&store, 0)?;
        let primary = other().upsert_state(memory("target", "peer"))?;
        store.import_state_revisions(&export(&other(), 0)?, at(3))?;
        let suffix = export(&store, 2)?;
        assert_eq!(suffix[0], original[2]);
        // Simulate the old export that projected a target before its move.
        let mut projected = suffix.clone();
        memory_payload(&mut projected[0]).superseded_by = Some(primary.id.clone());
        for known in [2, 3] {
            let (_peer_dir, open_peer) = fixture(remote);
            let peer = open_peer();
            peer.import_state_revisions(&original[..known], at(4))?;
            let mut missing = projected.clone();
            memory_payload(&mut missing[0]).superseded_by = Some(StateId(seq_iri(32)));
            let mut unrelated = projected.clone();
            unrelated[1].slug = "unrelated".into();
            let mut self_reference = projected.clone();
            self_reference[1].slug = "dependent".into();
            for bad in [missing, unrelated, self_reference] {
                let error = peer.import_state_revisions(&bad, at(5)).unwrap_err();
                if known == 2 {
                    assert!(matches!(error, StoreError::InvalidState(_)));
                } else {
                    assert!(matches!(error, StoreError::Tampered { .. }));
                }
                assert_eq!(export(&peer, 0)?, &original[..known]);
                assert!(peer.list_conflicts()?.is_empty());
            }
            // Exercise both a cursor suffix and an overlapping full export.
            let after = if known == 2 { 2 } else { 0 };
            peer.import_state_revisions(&export(&store, after)?, at(6))?;
            assert_eq!(peer.get_state(&old)?.unwrap().id, primary.id);
            assert_eq!(peer.get_state(&primary.id)?.unwrap().id, primary.id);
            assert_eq!(export(&peer, 2)?, suffix);
            let mut logged = peer.state_revisions(&dependent)?.pop().unwrap();
            assert_eq!(
                memory_payload(&mut logged).superseded_by.as_ref(),
                Some(&old)
            );

            // A peer that first accepted the old projection keeps those bytes,
            // even when another peer replays the same revision with the old ID.
            let (_legacy_dir, legacy) = fixture(remote);
            legacy().import_state_revisions(&original[..known], at(4))?;
            legacy().import_state_revisions(&projected, at(6))?;
            let logged = export(&legacy(), 2)?;
            assert_eq!(
                logged,
                if known == 2 { &projected } else { &suffix }.as_slice()
            );
            legacy().import_state_revisions(&suffix, at(7))?;
            assert_eq!(export(&legacy(), 2)?, logged);
        }
    }
    Ok(())
}

#[test]
fn duplicate_director_setting_keys_reject_ordinary_area_import() -> Result<(), StoreError> {
    for backend in ENGINES {
        let setting = authority_runtime_args(
            DIRECTOR_SETTING_SLUG.into(),
            serde_json::json!({}),
            at(1),
            "owner",
        );
        let (_dir, open, original) = legacy_slug(backend, setting, true)?;
        let event = RegistryEvent {
            event_id: seq_iri(23),
            at: at(2),
            by: "peer".into(),
            kind: RegistryEventKind::AreaUpsert(area("ordinary", None)),
        };
        let result = open().import_ordinary_registry_events(&[event]);
        assert!(
            matches!(&result, Err(StoreError::Tampered { id, .. }) if id == original.entry_id.iri()),
            "{backend:?}: {result:?}"
        );
        assert!(open().list_areas()?.is_empty());
        assert!(open().registry_events_after(0)?.is_empty());
        assert_eq!(open().state_revisions_after(0)?, [(1, original)]);
    }
    Ok(())
}

#[test]
fn duplicate_slug_spellings_refuse_writes_without_mutation() -> Result<(), StoreError> {
    for backend in ENGINES {
        let (_dir, open, original) = legacy_slug(backend, runtime(1), true)?;
        let store = open();
        let before = store.list_state(None, None)?;
        let mut next = original.clone();
        next.revision_id = RevisionId(seq_iri(21));
        next.entry_id = StateId(seq_iri(22));
        for err in [
            store.upsert_state(runtime(2)).unwrap_err(),
            store
                .delete_state_by_key(&original.scope, original.concern, "KEY")
                .unwrap_err(),
            store.import_state_revisions(&[next], at(3)).unwrap_err(),
        ] {
            assert!(matches!(err, StoreError::Tampered { .. }));
        }
        drop(store);
        assert_eq!(open().list_state(None, None)?, before);
        assert_eq!(open().state_revisions_after(0)?, [(1, original)]);
        assert!(open().list_conflicts()?.is_empty());
    }
    Ok(())
}

#[test]
fn conflicting_project_scope_keys_preserve_both_histories() -> Result<(), StoreError> {
    for backend in ENGINES {
        let (dir, open) = fixture(backend);
        // Temporarily move the first index aside to reproduce two distinct
        // live entries created by the old case-sensitive store.
        let first = open().upsert_state(project("demo", 1))?;
        let mut divergent = open().state_revisions(&first.id)?.remove(0);
        divergent.revision_id = RevisionId(seq_iri(13));
        divergent.payload = runtime(3).payload;
        open().import_state_revisions(&[divergent], at(4))?;
        let conflicts = open().list_conflicts()?;
        assert_eq!(conflicts.len(), 1);
        move_project_key(&dir, backend, "demo", "aside");
        let second = open().upsert_state(project("demo", 2))?;
        move_project_key(&dir, backend, "aside", "Demo");
        let log = open().state_revisions_after(0)?;
        assert_ne!(first.id, second.id);
        // Two ambiguous live keys are not a deleted and recreated generation.
        let mut replay = log[0].1.clone();
        replay.entry_id = second.id.clone();
        assert!(matches!(
            open().import_state_revisions(&[replay], at(5)),
            Err(StoreError::Tampered { id, .. }) if id == first.head_revision.0
        ));
        for spelling in ["demo", "deMO"] {
            if spelling != "demo" {
                move_project_key(&dir, backend, "demo", spelling);
            }
            let store = open();
            for (name, entry) in [("Demo", &first), (spelling, &second)] {
                let args = project(name, 3);
                assert_eq!(
                    store
                        .get_state_by_key(&args.scope, entry.concern, "key")?
                        .as_ref(),
                    Some(entry)
                );
                assert!(matches!(
                    store.upsert_state_if_current(args.clone(), Some(&entry.head_revision)),
                    Err(StoreError::Tampered { .. })
                ));
                assert!(matches!(
                    store.delete_state_by_key(&args.scope, entry.concern, "key"),
                    Err(StoreError::Tampered { .. })
                ));
            }
            assert!(matches!(
                store.upsert_state_if_current(project("dEmo", 4), None),
                Err(StoreError::Tampered { .. })
            ));
            assert!(matches!(
                store.resolve_conflict(&first.id, &first.head_revision, at(5), "owner"),
                Err(StoreError::Tampered { .. })
            ));
            drop(store);
            let store = open();
            assert_eq!(store.list_conflicts()?, conflicts);
            assert_eq!(store.get_state(&first.id)?.as_ref(), Some(&first));
            assert_eq!(store.get_state(&second.id)?.as_ref(), Some(&second));
            assert_eq!(store.state_revisions_after(0)?, log);
        }
    }
    Ok(())
}

fn check_project_scope_orders(backend: BackendKind) -> Result<(), StoreError> {
    for (first, second) in [("Demo", "demo"), ("demo", "Demo")] {
        let (_dir, open) = fixture(backend);
        let initial = open()
            .upsert_state_if_current(project(first, 1), None)?
            .unwrap();
        let store = open();
        assert!(
            store
                .upsert_state_if_current(project(second, 2), None)?
                .is_none(),
            "{backend:?} accepted a second create for {first} then {second}"
        );
        assert_eq!(initial.scope, StateScope::Project("demo".into()));
        assert_eq!(
            store.list_state(None, None)?,
            std::slice::from_ref(&initial)
        );
        assert_eq!(store.state_revisions_after(0)?.len(), 1);
        let current = store
            .upsert_state_if_current(project(second, 3), Some(&initial.head_revision))?
            .unwrap();
        assert_eq!(current.id, initial.id);
        drop(store);

        let store = open();
        for name in [first, second, "DEMO"] {
            let scope = StateScope::Project(name.into());
            assert_eq!(
                store
                    .get_state_by_key(&scope, current.concern, "KEY")?
                    .as_ref(),
                Some(&current)
            );
            assert_eq!(
                store.list_state(Some(&scope), None)?,
                std::slice::from_ref(&current)
            );
            assert!(
                store
                    .upsert_state_if_current(project(name, 4), Some(&initial.head_revision))?
                    .is_none()
            );
        }
        let latest = store.upsert_state(project(first, 5))?;
        assert_eq!(latest.id, current.id);
        assert_eq!(store.list_state(None, None)?, std::slice::from_ref(&latest));
        let history = store.state_revisions(&latest.id)?;
        assert_eq!(history.len(), 3);
        assert_eq!(history[1].parent_revisions, [initial.head_revision]);
        assert_eq!(history[2].parent_revisions, [current.head_revision]);
        assert!(store.delete_state_if_current(
            &StateScope::Project(second.into()),
            latest.concern,
            "key",
            &latest.head_revision
        )?);
        drop(store);
        assert!(open().list_state(None, None)?.is_empty());
        assert_eq!(open().state_revisions(&latest.id)?, history);
    }
    Ok(())
}

#[test]
fn redb_project_scope_orders_share_one_head() -> Result<(), StoreError> {
    check_project_scope_orders(BackendKind::Redb)
}

#[test]
fn ferro_project_scope_orders_share_one_head() -> Result<(), StoreError> {
    check_project_scope_orders(BackendKind::Ferro)
}

#[test]
fn concurrent_project_scope_creates_share_one_head() {
    for backend in ENGINES {
        let (_dir, open) = fixture(backend);
        let store = open();
        let start = std::sync::Barrier::new(2);
        let results = std::thread::scope(|threads| {
            let (start, store) = (&start, &store);
            let writers = [project("Demo", 1), project("demo", 2)].map(|args| {
                threads.spawn(move || {
                    start.wait();
                    store.upsert_state_if_current(args, None).unwrap()
                })
            });
            writers.map(|writer| writer.join().unwrap())
        });
        let winners: Vec<_> = results.into_iter().flatten().collect();
        assert_eq!(winners.len(), 1, "{backend:?}");
        drop(store);
        let store = open();
        assert_eq!(store.list_state(None, None).unwrap(), winners);
        assert_eq!(store.state_revisions_after(0).unwrap().len(), 1);
    }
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
fn concurrent_retirement_cannot_resurrect_a_deleted_memory() -> Result<(), StoreError> {
    for backend in ENGINES {
        let (_dir, open) = fixture(backend);
        let store = open();
        for _ in 0..8 {
            let entry = store.upsert_state(memory("rule", "original"))?;
            let start = std::sync::Barrier::new(2);
            let (deleted, retired) = std::thread::scope(|threads| {
                let delete = threads.spawn(|| {
                    start.wait();
                    store.delete_state_by_key(&entry.scope, entry.concern, &entry.slug)
                });
                start.wait();
                let retired = store.retire_memory(
                    &entry.scope,
                    &entry.slug,
                    MemoryLifecycle::Retired,
                    None,
                    at(2),
                    "owner",
                );
                (delete.join().unwrap(), retired)
            });
            assert!(deleted?);
            assert!(store.list_state(None, None)?.is_empty(), "{backend:?}");
            match retired {
                Ok(retired) => assert_eq!(retired.id, entry.id),
                Err(StoreError::NoSuchState(_) | StoreError::InvalidState(_)) => {
                    assert_eq!(store.state_revisions(&entry.id)?.len(), 1);
                }
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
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
