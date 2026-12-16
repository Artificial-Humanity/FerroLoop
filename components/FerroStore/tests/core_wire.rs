//! Standalone Wire behavior at the persistence and migration boundaries.

use fl_core::agent::{AgentRole, AreaRecord, RegisterAgentArgs, RegistryEvent, RegistryEventKind};
use fl_core::at::At;
use fl_core::ferrowire::{
    DURABLE_WIRE_RETENTION_MS, DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs,
    WireAddress, WireDeliveryClaim, WireDeliveryRuntime,
};
use fl_core::ids::{AgentId, MessageId, seq_iri};
use fl_core::state::{
    MergeMode, RuntimeEntry, SensitivityPatch, StatePayload, StateScope, UpsertStateArgs,
};
use fl_core::store::{AgentRegistry, MessageStore, StateStore, StoreError};
use fl_store::ferrostore::verify_redb_vs_ferrostore;
use fl_store::{AnyStore, BackendKind, FerroStore, RedbStore, migrate_redb_to_ferrostore};
use std::path::Path;

fn args(n: u64, to: &str) -> SendWireArgs {
    SendWireArgs {
        id: Some(MessageId(seq_iri(n))),
        sender_id: None,
        sender_name: "ada".into(),
        sender_host: None,
        to: WireAddress::parse(to).unwrap(),
        kind: MessageKind::Mail,
        urgency: MessageUrgency::Normal,
        durable: false,
        subject: "Dispatch".into(),
        body: "Ready".into(),
        reply_to: None,
        thread_id: None,
        deadline_at: None,
        at: At::from_unix_millis(10),
    }
}

fn marker_lifecycle<S: MessageStore>(open: impl Fn(&Path) -> S) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wire");
    let store = open(&path);
    assert!(matches!(
        store.mark_wire_awaiting_daemon(&MessageId(seq_iri(2)), At::from_unix_millis(1)),
        Err(StoreError::MessageNotFound(_))
    ));
    assert!(store.list_wire_awaiting_daemon().unwrap().is_empty());
    let (manual, _) = store.send_wire(args(2, "bea")).unwrap();
    let queued = At::from_unix_millis(11);
    store
        .mark_wire_awaiting_daemon(&manual.id, queued.clone())
        .unwrap();
    store
        .mark_wire_awaiting_daemon(&manual.id, At::from_unix_millis(12))
        .unwrap();
    let mut direct = args(3, "bea");
    direct.durable = true;
    let (message, receipts) = store.send_wire_awaiting_daemon(direct.clone()).unwrap();
    let (broadcast, _) = store.send_wire_awaiting_daemon(args(1, "@all")).unwrap();
    let expected = vec![
        (broadcast.id.clone(), broadcast.created_at.clone()),
        (manual.id.clone(), queued),
        (message.id.clone(), message.created_at.clone()),
    ];
    drop(store);

    let store = open(&path);
    assert_eq!(store.list_wire_awaiting_daemon().unwrap(), expected);
    assert_eq!(
        store
            .wire_unattempted_delivery_proofs(&[&message.id])
            .unwrap(),
        receipts
    );
    assert!(
        store
            .send_wire_once_awaiting_daemon(direct.clone())
            .unwrap()
            .is_none()
    );
    for _ in 0..2 {
        store.clear_wire_awaiting_daemon(&manual.id).unwrap();
    }
    store
        .update_wire_receipt(
            &message.id,
            "bea",
            DeliveryStatus::Acked,
            false,
            At::from_unix_millis(12),
        )
        .unwrap()
        .unwrap();
    assert_eq!(store.prune_wire(At::from_unix_millis(13)).unwrap(), 1);
    drop(store);

    let store = open(&path);
    assert_eq!(store.list_wire_awaiting_daemon().unwrap(), expected[2..]);
    assert_eq!(
        store
            .prune_wire(At::from_unix_millis(10 + DURABLE_WIRE_RETENTION_MS))
            .unwrap(),
        1
    );
    assert!(store.list_wire_awaiting_daemon().unwrap().is_empty());
    assert!(
        store
            .send_wire_once_awaiting_daemon(direct)
            .unwrap()
            .is_some()
    );
}

#[test]
fn redb_reopens_and_prunes_markers() {
    marker_lifecycle(|path| RedbStore::open(path).unwrap());
}

#[test]
fn ferro_reopens_and_prunes_markers() {
    marker_lifecycle(|path| FerroStore::open(path).unwrap());
}

fn retained_id_preserves_delivery(store: &impl MessageStore) {
    let (message, receipts) = store.send_wire_awaiting_daemon(args(1, "bea")).unwrap();
    let replacement = args(1, "cy");
    // Try to replace the envelope both before and after the original claim.
    for can_claim in [true, false] {
        let admissions = store.list_wire_delivery_admissions().unwrap();
        for result in [
            store.send_wire(replacement.clone()),
            store.send_wire_awaiting_daemon(replacement.clone()),
            store.send_wire_recover_hosted(replacement.clone(), At::from_unix_millis(12)),
        ] {
            assert!(matches!(
                result,
                Err(StoreError::AlreadyExists(id)) if &id == message.id.iri()
            ));
        }
        assert!(
            store
                .send_wire_once_awaiting_daemon(replacement.clone())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.wire_messages_after(0).unwrap(),
            [(1, message.clone())]
        );
        assert_eq!(
            store.wire_receipts_after(0).unwrap(),
            [(1, receipts[0].clone())]
        );
        assert_eq!(store.list_wire_receipts(&message.id).unwrap(), receipts);
        assert_eq!(store.list_wire_delivery_admissions().unwrap(), admissions);
        assert_eq!(store.claim_wire_delivery(&receipts[0]).unwrap(), can_claim);
        assert!(
            store
                .wire_guarded_delivery_messages(&[&message.id])
                .unwrap()
                .contains(&message.id)
        );
    }
}

#[test]
fn redb_rejects_retained_ids_across_send_modes() {
    let dir = tempfile::tempdir().unwrap();
    retained_id_preserves_delivery(&RedbStore::open(&dir.path().join("wire.redb")).unwrap());
}

#[test]
fn ferro_rejects_retained_ids_across_send_modes() {
    let dir = tempfile::tempdir().unwrap();
    retained_id_preserves_delivery(&FerroStore::open(dir.path().join("wire.fls")).unwrap());
}

fn stale_receipt_after_prune(store: &impl MessageStore) {
    let mut send = args(1, "bea");
    let (message, old) = store.send_wire_awaiting_daemon(send.clone()).unwrap();
    store
        .update_wire_receipt(
            &message.id,
            "bea",
            DeliveryStatus::Acked,
            false,
            At::from_unix_millis(11),
        )
        .unwrap()
        .unwrap();
    assert_eq!(store.prune_wire(At::from_unix_millis(12)).unwrap(), 1);

    send.at = At::from_unix_millis(13);
    let (_, current) = store.send_wire_awaiting_daemon(send).unwrap();
    assert!(!store.claim_wire_delivery(&old[0]).unwrap());
    assert!(store.claim_wire_delivery(&current[0]).unwrap());
}

#[test]
fn redb_rejects_a_stale_receipt_after_reinsertion() {
    let dir = tempfile::tempdir().unwrap();
    stale_receipt_after_prune(&RedbStore::open(&dir.path().join("wire.redb")).unwrap());
}

#[test]
fn ferro_rejects_a_stale_receipt_after_reinsertion() {
    let dir = tempfile::tempdir().unwrap();
    stale_receipt_after_prune(&FerroStore::open(dir.path().join("wire.fls")).unwrap());
}

fn compete<T: Send>(operation: impl Fn() -> T + Sync) -> [T; 2] {
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let workers = [(); 2].map(|_| {
            scope.spawn(|| {
                start.wait();
                operation()
            })
        });
        workers.map(|worker| worker.join().unwrap())
    })
}

fn concurrent_send_and_claim(store: &(impl MessageStore + Sync)) {
    let [first, second] = compete(|| {
        store
            .send_wire_once_awaiting_daemon(args(1, "bea"))
            .unwrap()
    });
    assert_ne!(first.is_some(), second.is_some());
    let (message, receipts) = first.or(second).unwrap();
    assert_eq!(store.wire_messages_after(0).unwrap(), [(1, message)]);
    assert_eq!(
        store.wire_receipts_after(0).unwrap(),
        [(1, receipts[0].clone())]
    );

    let [first, second] = compete(|| store.claim_wire_delivery(&receipts[0]).unwrap());
    assert_ne!(first, second);
    assert!(store.list_wire_delivery_admissions().unwrap().is_empty());
}

#[test]
fn redb_concurrent_send_once_and_claim_each_have_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    concurrent_send_and_claim(&RedbStore::open(&dir.path().join("wire.redb")).unwrap());
}

#[test]
fn ferro_concurrent_send_once_and_claim_each_have_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    concurrent_send_and_claim(&FerroStore::open(dir.path().join("wire.fls")).unwrap());
}

#[test]
fn concurrent_exact_receipt_updates_journal_both_attempts() -> Result<(), StoreError> {
    let dir = tempfile::tempdir().unwrap();
    for store in [
        AnyStore::from(RedbStore::open(&dir.path().join("wire.redb"))?),
        AnyStore::from(FerroStore::open(dir.path().join("wire.fls"))?),
    ] {
        let (message, receipts) = store.send_wire_awaiting_daemon(args(1, "bea"))?;
        let sent = &receipts[0];
        assert!(store.claim_wire_delivery(sent)?);

        let mut updates = compete(|| {
            store
                .update_wire_receipt_for_recipient_id(
                    &message.id,
                    &sent.recipient_id,
                    DeliveryStatus::Delivered,
                    true,
                    At::from_unix_millis(11),
                )
                .unwrap()
                .unwrap()
        });
        updates.sort_unstable_by_key(|receipt| receipt.attempts);
        let [first, second] = updates;
        assert_eq!([first.attempts, second.attempts], [1, 2]);
        assert_eq!(
            store.list_wire_receipts(&message.id)?,
            std::slice::from_ref(&second)
        );
        assert_eq!(
            store.wire_receipts_after(0)?,
            [(1, sent.clone()), (2, first), (3, second)]
        );
    }
    Ok(())
}

fn exact_receipt_after_claim(store: AnyStore) -> Result<(), StoreError> {
    let mut agent = store.register_agent(RegisterAgentArgs {
        display_name: "Bea".into(),
        email: None,
        project: "project".into(),
        role: AgentRole::Assistant,
        extra_areas: vec![],
        create_area: true,
        replace: false,
        at: At::from_unix_millis(1),
        by: "owner".into(),
    })?;
    let (message, receipts) = store.send_wire_awaiting_daemon(args(1, "bea"))?;
    let sent = &receipts[0];
    assert!(store.claim_wire_delivery(sent)?);

    // A peer aliases the sent ID to a new ID that sorts first in the Inbox.
    let mut other = sent.clone();
    other.recipient_id = seq_iri(2);
    agent.id = AgentId(other.recipient_id.clone());
    store.import_registry_events(&[RegistryEvent {
        event_id: seq_iri(3),
        at: At::from_unix_millis(11),
        by: "owner".into(),
        kind: RegistryEventKind::AgentUpsert(agent),
    }])?;
    let resolved = store
        .get_agent(&AgentId(sent.recipient_id.clone()))?
        .unwrap();
    assert_eq!(resolved.id.iri(), &other.recipient_id);
    let record = |id: &MessageId, recipient| {
        store.update_wire_receipt_for_recipient_id(
            id,
            recipient,
            DeliveryStatus::Delivered,
            true,
            At::from_unix_millis(12),
        )
    };
    assert_eq!(record(&message.id, &other.recipient_id)?, None);
    let missing = MessageId(seq_iri(4));
    assert!(matches!(
        record(&missing, &sent.recipient_id),
        Err(StoreError::MessageNotFound(id)) if id == missing
    ));
    let report = store.import_wire_batch(&[], std::slice::from_ref(&other))?;
    assert_eq!(report.imported_receipts, 1);
    assert_eq!(
        store.list_wire_receipts(&message.id)?,
        [other.clone(), sent.clone()]
    );

    let updated = record(&message.id, &sent.recipient_id)?.unwrap();
    assert_eq!(updated.message_id, message.id);
    assert_eq!(updated.recipient_id, sent.recipient_id);
    assert_eq!(updated.status, DeliveryStatus::Delivered);
    assert_eq!(updated.attempts, 1);
    assert_eq!(updated.updated_at, At::from_unix_millis(12));
    assert_eq!(
        store.list_wire_receipts(&message.id)?,
        [other, updated.clone()]
    );
    assert_eq!(store.wire_receipts_after(2)?, [(3, updated)]);
    assert!(!store.claim_wire_delivery(sent)?);
    Ok(())
}

#[test]
fn redb_records_the_claimed_recipient_despite_an_alias() -> Result<(), StoreError> {
    let dir = tempfile::tempdir().unwrap();
    exact_receipt_after_claim(RedbStore::open(&dir.path().join("wire.redb"))?.into())
}

#[test]
fn ferro_records_the_claimed_recipient_despite_an_alias() -> Result<(), StoreError> {
    let dir = tempfile::tempdir().unwrap();
    exact_receipt_after_claim(FerroStore::open(dir.path().join("wire.fls"))?.into())
}

fn legacy_runtime_claim(backend: BackendKind) -> Result<(), StoreError> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wire.redb");
    let entry = RedbStore::open(&path)?.upsert_state(UpsertStateArgs {
        scope: StateScope::Workspace,
        slug: "route-bea".into(),
        sensitivity: SensitivityPatch::Inherit,
        payload: StatePayload::Runtime(RuntimeEntry {
            value: 1.into(),
            merge_mode: MergeMode::Conflict,
        }),
        at: At::from_unix_millis(1),
        by: "owner".into(),
    })?;
    // Keep the same head, but store its index key with the legacy spelling.
    {
        let db = redb::Database::open(&path).unwrap();
        let tx = db.begin_write().unwrap();
        {
            let mut keys = tx
                .open_table(redb::TableDefinition::<(&str, &str, &str), &str>::new(
                    "state_keys",
                ))
                .unwrap();
            keys.remove(("workspace", "runtime", "route-bea"))
                .unwrap()
                .unwrap();
            keys.insert(("workspace", "runtime", "ROUTE-BEA"), entry.id.as_str())
                .unwrap();
        }
        tx.commit().unwrap();
    }
    let redb = RedbStore::open(&path)?;
    let store = match backend {
        BackendKind::Redb => AnyStore::from(redb),
        BackendKind::Ferro => {
            let ferro = FerroStore::open(dir.path().join("wire.fls"))?;
            migrate_redb_to_ferrostore(&redb, &ferro)?;
            AnyStore::from(ferro)
        }
    };
    let (message, receipts) = store.send_wire_awaiting_daemon(args(1, "bea"))?;
    let admissions = store.list_wire_delivery_admissions()?;
    let mut runtime = WireDeliveryRuntime {
        slug: "Route-Bea".into(),
        head_revision: None,
    };
    assert_eq!(
        store.claim_wire_delivery_if_runtime(&receipts[0], Some(&runtime))?,
        WireDeliveryClaim::RuntimeChanged
    );
    assert_eq!(store.list_wire_delivery_admissions()?, admissions);
    assert_eq!(
        store.wire_unattempted_delivery_proofs(&[&message.id])?,
        receipts
    );
    runtime.head_revision = Some(entry.head_revision);
    assert_eq!(
        store.claim_wire_delivery_if_runtime(&receipts[0], Some(&runtime))?,
        WireDeliveryClaim::Claimed
    );
    assert!(store.list_wire_delivery_admissions()?.is_empty());
    assert!(
        store
            .wire_unattempted_delivery_proofs(&[&message.id])?
            .is_empty()
    );
    assert!(!store.claim_wire_delivery(&receipts[0])?);
    Ok(())
}

#[test]
fn redb_claim_checks_the_legacy_runtime_key() -> Result<(), StoreError> {
    legacy_runtime_claim(BackendKind::Redb)
}

#[test]
fn ferro_claim_checks_the_legacy_runtime_key() -> Result<(), StoreError> {
    legacy_runtime_claim(BackendKind::Ferro)
}

#[test]
fn on_disk_ferro_meets_the_message_store_contract() {
    fl_core::conformance::message_store(|| {
        let dir = tempfile::tempdir().unwrap();
        let store = FerroStore::open(dir.path().join("wire.fls")).unwrap();
        (store, dir)
    });
}

// Exhaust the receipt journal so the failure occurs after staging the
// envelope, its indexes, and the pending inbox row.
fn assert_receipt_failure_rolls_back(store: &impl MessageStore) {
    let id = MessageId(seq_iri(9));
    assert!(store.send_wire_awaiting_daemon(args(9, "bea")).is_err());
    assert!(store.get_wire_message(&id).unwrap().is_none());
    assert!(store.list_wire_thread(&id).unwrap().is_empty());
    assert!(store.wire_messages_after(0).unwrap().is_empty());
    assert!(store.wire_receipts_after(0).unwrap().is_empty());
    assert!(store.list_wire_awaiting_daemon().unwrap().is_empty());
    let (retry, _) = store.send_wire_awaiting_daemon(args(9, "@all")).unwrap();
    assert_eq!(store.wire_messages_after(0).unwrap(), [(1, retry)]);
    assert!(store.list_wire_receipts(&id).unwrap().is_empty());
}

fn stores_with_full_receipt_journal(dir: &Path) -> [AnyStore; 2] {
    let path = dir.join("wire.redb");
    {
        let db = redb::Database::open(&path).unwrap();
        let tx = db.begin_write().unwrap();
        tx.open_table(redb::TableDefinition::<&str, u64>::new("meta"))
            .unwrap()
            .insert("next_wire_rcpt_seq", u64::MAX)
            .unwrap();
        tx.commit().unwrap();
    }
    let redb = RedbStore::open(&path).unwrap();
    let ferro = FerroStore::open(dir.join("wire.fls")).unwrap();
    migrate_redb_to_ferrostore(&redb, &ferro).unwrap();
    [redb.into(), ferro.into()]
}

#[test]
fn receipt_journal_failure_rolls_back_both_engines() {
    let dir = tempfile::tempdir().unwrap();
    drop(RedbStore::open(&dir.path().join("wire.redb")).unwrap());
    for store in stores_with_full_receipt_journal(dir.path()) {
        assert_receipt_failure_rolls_back(&store);
    }
}

#[test]
fn exact_receipt_update_rolls_back_on_journal_failure() -> Result<(), StoreError> {
    let dir = tempfile::tempdir().unwrap();
    let redb = RedbStore::open(&dir.path().join("wire.redb"))?;
    let (message, receipts) = redb.send_wire_awaiting_daemon(args(1, "bea"))?;
    assert!(redb.claim_wire_delivery(&receipts[0])?);
    drop(redb);
    for store in stores_with_full_receipt_journal(dir.path()) {
        let error = store
            .update_wire_receipt_for_recipient_id(
                &message.id,
                &receipts[0].recipient_id,
                DeliveryStatus::Delivered,
                true,
                At::from_unix_millis(11),
            )
            .unwrap_err();
        assert!(
            matches!(error, StoreError::Backend(ref detail) if detail.contains("overflow")),
            "{error:?}"
        );
        assert_eq!(store.list_wire_receipts(&message.id)?, receipts);
        assert_eq!(store.wire_receipts_after(0)?, [(1, receipts[0].clone())]);
        assert!(!store.claim_wire_delivery(&receipts[0])?);
    }
    Ok(())
}

fn groups<S: MessageStore + AgentRegistry>(store: S) {
    for (key, path) in [("ops", None), ("project", Some("/work"))] {
        store
            .upsert_area(AreaRecord {
                area_key: key.into(),
                name: key.into(),
                path: path.map(String::from),
                parent: None,
                purpose: "Test".into(),
                updated_at: At::from_unix_millis(1),
                by: "owner".into(),
            })
            .unwrap();
    }
    for name in ["Ada", "Bea"] {
        store
            .register_agent(RegisterAgentArgs {
                display_name: name.into(),
                email: None,
                project: "project".into(),
                role: AgentRole::Assistant,
                extra_areas: vec!["ops".into()],
                create_area: false,
                replace: false,
                at: At::from_unix_millis(2),
                by: "owner".into(),
            })
            .unwrap();
    }
    for address in ["@missing", "@project", "@tree:ops/tester"] {
        let refused = args(1, address);
        assert!(matches!(
            store.send_wire_awaiting_daemon(refused.clone()),
            Err(StoreError::InvalidState(_))
        ));
        assert!(
            store
                .get_wire_message(refused.id.as_ref().unwrap())
                .unwrap()
                .is_none()
        );
    }
    assert!(store.wire_messages_after(0).unwrap().is_empty());
    assert!(store.wire_receipts_after(0).unwrap().is_empty());
    assert!(store.list_wire_awaiting_daemon().unwrap().is_empty());
    let (mut message, receipts) = store
        .send_wire_once_awaiting_daemon(args(1, "@ops"))
        .unwrap()
        .unwrap();
    assert_eq!(store.wire_messages_after(0).unwrap()[0].0, 1);
    assert_eq!(store.wire_receipts_after(0).unwrap()[0].0, 1);
    assert!(message.sender_id.is_some());
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].recipient_name, "bea");
    for (n, key, count) in [(2, "ops", 1), (3, "project", 0), (4, "missing", 0)] {
        message.id = MessageId(seq_iri(n));
        message.to = WireAddress::Group(key.into());
        let report = store
            .import_wire_batch(std::slice::from_ref(&message), &[])
            .unwrap();
        assert!(report.new_legacy.contains(&message.id));
        let imported = store.list_wire_receipts(&message.id).unwrap();
        assert_eq!(imported.len(), count);
        if count > 0 {
            assert_eq!(imported[0].recipient_name, "bea");
        }
    }
    assert_eq!(store.list_wire_awaiting_daemon().unwrap().len(), 1);
}

#[test]
fn redb_checks_groups_before_commit_and_expands_imports() {
    let dir = tempfile::tempdir().unwrap();
    groups(RedbStore::open(&dir.path().join("wire.redb")).unwrap());
}

#[test]
fn ferro_checks_groups_before_commit_and_expands_imports() {
    let dir = tempfile::tempdir().unwrap();
    groups(FerroStore::open(dir.path().join("wire.fls")).unwrap());
}

#[test]
fn migration_keeps_queue_times_claims_and_inbox_only_history() {
    let dir = tempfile::tempdir().unwrap();
    let redb = RedbStore::open(&dir.path().join("src.redb")).unwrap();
    let source = FerroStore::in_memory();
    redb.send_wire_awaiting_daemon(args(5, "@all")).unwrap();
    let (direct, receipts) = redb.send_wire_awaiting_daemon(args(6, "bea")).unwrap();
    let (claimed, taken) = redb.send_wire_awaiting_daemon(args(7, "bea")).unwrap();
    assert!(redb.claim_wire_delivery(&taken[0]).unwrap());
    let (history, incoming) = source.send_wire(args(8, "bea")).unwrap();
    redb.import_wire_batch_with_delivery(
        std::slice::from_ref(&history),
        &incoming,
        Some(history.created_at.clone()),
        &Default::default(),
    )
    .unwrap();
    let target = dir.path().join("migrated.fls");
    let dest = FerroStore::open(&target).unwrap();
    migrate_redb_to_ferrostore(&redb, &dest).unwrap();
    drop(dest);
    let dest = FerroStore::open(&target).unwrap();
    let report = verify_redb_vs_ferrostore(&redb, &dest).unwrap();
    assert!(report.is_clean(), "{:?}", report.mismatches());
    for name in [
        "wire_awaiting_daemon",
        "wire_awaiting_hosted",
        "wire_claimed_hosted",
        "wire_peer_inbox_only",
    ] {
        let table = report.tables.iter().find(|t| t.table == name).unwrap();
        assert_eq!((table.redb_rows, table.ferro_rows), (1, 1), "{name}");
    }
    assert_eq!(
        dest.list_wire_delivery_admissions().unwrap(),
        redb.list_wire_delivery_admissions().unwrap()
    );
    assert_eq!(
        dest.wire_unattempted_delivery_proofs(&[&direct.id])
            .unwrap(),
        receipts
    );
    assert!(dest.claim_wire_delivery(&receipts[0]).unwrap());
    for id in [&claimed.id, &history.id] {
        dest.mark_wire_awaiting_daemon(id, At::from_unix_millis(20))
            .unwrap();
    }
    assert_eq!(
        dest.list_wire_awaiting_daemon().unwrap(),
        vec![(MessageId(seq_iri(5)), At::from_unix_millis(10))]
    );
    assert!(!dest.claim_wire_delivery(&taken[0]).unwrap());
    assert!(!dest.claim_wire_delivery(&incoming[0]).unwrap());
}
