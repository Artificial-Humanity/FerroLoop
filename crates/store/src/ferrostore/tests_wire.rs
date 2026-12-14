//! `list_wire_inbox` and `update_wire_receipt` match a receipt to an agent
//! directly when they can, and look up a redirect only when they cannot.

use super::{FerroStore, FerroStoreServer, doc};
use fl_core::agent::{AgentRecord, AgentRole, RegisterAgentArgs};
use fl_core::at::At;
use fl_core::ferrowire::{
    DeliveryReceipt, DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress,
    WireFilter, WireMessage, WireQueueGuardArm, WireQueueGuardQuery,
};
use fl_core::ids::Kind;
use fl_core::iri::Iri;
use fl_core::store::{AgentRegistry, MessageStore, WireReceiptSnapshot};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

fn register(store: &FerroStore, name: &str) -> AgentRecord {
    store
        .register_agent(RegisterAgentArgs {
            display_name: name.into(),
            email: None,
            project: format!("{}-project", name.to_ascii_lowercase()),
            role: AgentRole::Lead,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(1),
            by: "owner".into(),
        })
        .unwrap()
}

fn send(store: &FerroStore, to: &str, subject: &str, at: u64) -> WireMessage {
    store
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName(to.into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: subject.into(),
            body: "body".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(at),
        })
        .unwrap()
        .0
}

fn receipt(msg: &WireMessage, id: &str, name: &str, status: DeliveryStatus) -> DeliveryReceipt {
    DeliveryReceipt {
        message_id: msg.id.clone(),
        recipient_id: Iri::parse(id).unwrap(),
        recipient_name: name.into(),
        status,
        attempts: 0,
        updated_at: At::from_unix_millis(50),
        acked_at: (status == DeliveryStatus::Acked).then(|| At::from_unix_millis(50)),
    }
}

fn import(store: &FerroStore, receipts: &[DeliveryReceipt]) {
    let report = store.import_wire_batch(&[], receipts).unwrap();
    assert_eq!(report.imported_receipts, receipts.len(), "{report:?}");
}

/// Point `old` at `new`, as a re-registration under a new id does.
fn redirect(store: &FerroStore, old: &Iri, new: &Iri) {
    store
        .with_write(|txn| doc::alias_unpublished(txn, Kind::Agent, old, new))
        .unwrap();
}

fn unread_for(store: &FerroStore, query: &str) -> BTreeSet<(String, String)> {
    store
        .list_wire_inbox(&WireFilter {
            recipient: Some(query.into()),
            unread_only: true,
            ..WireFilter::default()
        })
        .unwrap()
        .into_iter()
        .map(|item| {
            (
                item.message.subject,
                item.receipt.recipient_id.as_str().to_string(),
            )
        })
        .collect()
}

/// Alice's inbox: one receipt of each way to match her, one acked and one
/// expired receipt that would match, and Bob's receipt.
struct Inbox {
    alice: AgentRecord,
    old_alice: Iri,
    expected: BTreeSet<(String, String)>,
}

fn alice_inbox(store: &FerroStore) -> Inbox {
    let alice = register(store, "Alice");
    register(store, "Bob");
    let old_alice = crate::mint().unwrap();
    let alice_id = alice.id.as_str().to_string();
    send(store, "alice", "direct", 10);
    let by_name = send(store, "bob", "by-name", 11);
    let by_case = send(store, "bob", "by-case", 12);
    let by_redirect = send(store, "bob", "by-redirect", 13);
    let acked = send(store, "alice", "acked", 14);
    let expired = send(store, "bob", "expired", 15);
    import(
        store,
        &[
            receipt(
                &by_name,
                "urn:x:alice-elsewhere",
                "alice",
                DeliveryStatus::Pending,
            ),
            receipt(
                &by_case,
                "urn:x:alice-loud",
                "ALICE",
                DeliveryStatus::Pending,
            ),
            // Matches only through the redirect: neither its id nor its name is Alice's.
            receipt(
                &by_redirect,
                old_alice.as_str(),
                "alice-before",
                DeliveryStatus::Delivered,
            ),
            receipt(
                &expired,
                "urn:x:alice-gone",
                "alice",
                DeliveryStatus::Expired,
            ),
        ],
    );
    redirect(store, &old_alice, alice.id.iri());
    store
        .update_wire_receipt(
            &acked.id,
            &alice_id,
            DeliveryStatus::Acked,
            false,
            At::from_unix_millis(60),
        )
        .unwrap()
        .expect("the acked receipt");
    let expected = [
        ("direct", alice_id.as_str()),
        ("by-name", "urn:x:alice-elsewhere"),
        ("by-case", "urn:x:alice-loud"),
        ("by-redirect", old_alice.as_str()),
    ]
    .into_iter()
    .map(|(subject, id)| (subject.to_string(), id.to_string()))
    .collect();
    Inbox {
        alice,
        old_alice,
        expected,
    }
}

#[test]
fn an_unread_inbox_matches_by_id_name_case_and_redirect_and_skips_acked_and_expired() {
    let store = FerroStore::in_memory();
    let inbox = alice_inbox(&store);
    for query in ["alice", "Alice", "ALICE", " alice "] {
        assert_eq!(unread_for(&store, query), inbox.expected, "query {query:?}");
    }
    // A query by id compares a receipt's name with the agent's name key
    // exactly; only a query by name ignores case.
    let mut by_id = inbox.expected.clone();
    by_id.retain(|(subject, _)| subject != "by-case");
    for query in [
        inbox.alice.id.as_str(),
        inbox.old_alice.as_str(),
        "urn:fl:agent:alice",
    ] {
        assert_eq!(unread_for(&store, query), by_id, "query {query:?}");
    }
    // Bob's receipts are his alone.
    let bob: BTreeSet<String> = unread_for(&store, "bob")
        .into_iter()
        .map(|(subject, _)| subject)
        .collect();
    let want: BTreeSet<String> = ["by-name", "by-case", "by-redirect", "expired"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(bob, want);
    // Without `unread_only` the acked and expired receipts are listed.
    let all = store
        .list_wire_inbox(&WireFilter {
            recipient: Some("alice".into()),
            ..WireFilter::default()
        })
        .unwrap();
    let subjects: BTreeSet<String> = all.into_iter().map(|item| item.message.subject).collect();
    for subject in ["acked", "expired", "direct", "by-redirect"] {
        assert!(
            subjects.contains(subject),
            "{subject} missing: {subjects:?}"
        );
    }
}

#[test]
fn an_ack_by_the_new_id_still_finds_a_receipt_addressed_to_the_old_one() {
    let store = FerroStore::in_memory();
    let inbox = alice_inbox(&store);
    let msg = store
        .list_wire_inbox(&WireFilter {
            recipient: Some("alice".into()),
            unread_only: true,
            ..WireFilter::default()
        })
        .unwrap()
        .into_iter()
        .find(|item| item.message.subject == "by-redirect")
        .unwrap()
        .message;
    let acked = store
        .update_wire_receipt(
            &msg.id,
            inbox.alice.id.as_str(),
            DeliveryStatus::Acked,
            false,
            At::from_unix_millis(70),
        )
        .unwrap()
        .expect("the redirected receipt");
    assert_eq!(acked.recipient_id, inbox.old_alice);
    assert_eq!(acked.status, DeliveryStatus::Acked);
}

// ---- requests over a remote store ------------------------------------------------

struct Served {
    server: FerroStoreServer,
    client: FerroStore,
    _dir: Option<tempfile::TempDir>,
}

fn serve(store: FerroStore) -> Served {
    let dir = tempfile::tempdir().unwrap();
    let sock: PathBuf = dir.path().join("s.sock");
    let server = FerroStoreServer::bind_unix(&sock, store).unwrap();
    let client = FerroStore::connect_uri(&format!("unix://{}", sock.display())).unwrap();
    Served {
        server,
        client,
        _dir: Some(dir),
    }
}

impl Served {
    /// Requests the server ran for `f`, its session's close included.
    fn requests<T>(&self, f: impl FnOnce(&FerroStore) -> T) -> (u64, T) {
        self.settle();
        let before = self.server.dispatched();
        let out = f(&self.client);
        self.settle();
        (self.server.dispatched() - before, out)
    }

    /// Wait until no read session is open: a close is sent without waiting
    /// for its reply, and `dispatch` counts a request before it runs it.
    fn settle(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.server.open_sessions() != 0 {
            assert!(Instant::now() < deadline, "a session stayed open");
            thread::sleep(Duration::from_millis(2));
        }
    }
}

pub(super) fn receipt_snapshot_args(at: u64) -> SendWireArgs {
    SendWireArgs {
        id: Some(fl_core::ids::MessageId(fl_core::ids::seq_iri(100 + at))),
        sender_id: None,
        sender_name: "jarvis".into(),
        sender_host: None,
        to: WireAddress::AgentName("recipient".into()),
        kind: MessageKind::Mail,
        urgency: MessageUrgency::Normal,
        durable: false,
        subject: "Catch-up".into(),
        body: "Receipt history".into(),
        reply_to: None,
        thread_id: None,
        deadline_at: None,
        at: At::from_unix_millis(at),
    }
}

fn check_wire_receipt_snapshot(store: &impl MessageStore) {
    let (legacy, legacy_receipts) = store.send_wire(receipt_snapshot_args(1)).unwrap();
    let legacy_pending = legacy_receipts.into_iter().next().unwrap();
    let (mut tree, tree_receipts) = fl_core::MemStore::default()
        .send_wire(receipt_snapshot_args(2))
        .unwrap();
    tree.to = WireAddress::parse("@tree:ops/tester").unwrap();
    let tree_pending = tree_receipts.into_iter().next().unwrap();
    let mut tree_acked = tree_pending.clone();
    tree_acked.status = DeliveryStatus::Acked;
    tree_acked.acked_at = Some(tree_acked.updated_at.clone());
    assert!(
        store
            .import_wire_batch(&[tree], &[tree_pending.clone(), tree_acked.clone()])
            .unwrap()
            .is_clean()
    );
    let legacy_delivered = store
        .update_wire_receipt(
            &legacy.id,
            &legacy_pending.recipient_name,
            DeliveryStatus::Delivered,
            false,
            At::from_unix_millis(3),
        )
        .unwrap()
        .unwrap();

    let tree_id = tree_pending.message_id.clone();
    let expected = [
        (1, legacy_pending),
        (2, tree_pending),
        (3, tree_acked),
        (4, legacy_delivered),
    ];
    assert_eq!(
        store.wire_receipt_snapshot_after(0).unwrap(),
        WireReceiptSnapshot {
            rows: expected.to_vec(),
            tree_messages: [tree_id].into(),
        },
    );
    assert_eq!(
        store.wire_receipt_snapshot_after(2).unwrap(),
        WireReceiptSnapshot {
            rows: expected[2..].to_vec(),
            tree_messages: Default::default(),
        },
    );
    assert_eq!(store.wire_receipts_after(0).unwrap(), expected);
    assert_eq!(store.prune_wire(At::from_unix_millis(4)).unwrap(), 1);
    assert_eq!(
        store.wire_receipt_snapshot_after(0).unwrap(),
        WireReceiptSnapshot {
            rows: vec![expected[0].clone(), expected[3].clone()],
            tree_messages: Default::default(),
        },
    );
    assert_eq!(
        store.wire_receipt_snapshot_after(u64::MAX).unwrap(),
        WireReceiptSnapshot::default(),
    );
}

#[test]
fn ack_dependent_wire_claim_refuses_remote_and_adapted_stores() {
    use super::{SyncAdapter, SyncBatch, SyncMode};
    use fl_core::StoreError;
    use fl_core::ferrowire::WireDeliveryRuntime;
    use fl_core::ids::{RevisionId, seq_iri};
    use fl_core::wire_queue_retention::{
        WireQueueRetentionOp, WireQueueRetentionResult, WireQueueTailAdmission, WireQueueTailClaim,
    };
    use std::sync::Arc;

    struct RejectUnexpectedCommit;
    impl SyncAdapter for RejectUnexpectedCommit {
        fn name(&self) -> &str {
            "unexpected-commit"
        }
        fn on_commit(&self, _batch: &SyncBatch) -> Result<(), StoreError> {
            panic!("an adapted claim committed")
        }
    }

    let served = serve(FerroStore::in_memory());
    let local = served.server.store();
    let head = local
        .send_wire(receipt_snapshot_args(1))
        .unwrap()
        .1
        .remove(0);
    let (selected, mut receipts) = local
        .send_wire_awaiting_daemon(receipt_snapshot_args(2))
        .unwrap();
    let tail = receipts.remove(0);
    assert_eq!(
        local.arm_wire_queue_guard(&head, true).unwrap(),
        WireQueueGuardArm::Armed
    );
    let term = RevisionId(seq_iri(55));
    let WireQueueRetentionResult::StartupHeads(mut heads) = local
        .wire_queue_retention(&WireQueueRetentionOp::BeginWithHeads {
            previous: None,
            term: term.clone(),
        })
        .unwrap()
    else {
        panic!("startup did not reserve the guarded receipt");
    };
    local
        .update_wire_receipt_for_recipient_id(
            &head.message_id,
            &head.recipient_id,
            DeliveryStatus::Acked,
            false,
            At::from_unix_millis(3),
        )
        .unwrap()
        .unwrap();
    let proof = WireQueueTailAdmission::new(
        term,
        heads.remove(0).pin,
        local.wire_messages_after(0).unwrap().remove(1).0,
        &selected,
    )
    .unwrap();
    let runtime = WireDeliveryRuntime {
        slug: "hosted-session-codex-recipient".into(),
        head_revision: None,
    };
    let admissions = local.list_wire_delivery_admissions().unwrap();
    let (requests, result) = served.requests(|client| {
        client.claim_wire_delivery_after_ack(&selected, &tail, &runtime, &proof)
    });
    assert_eq!(requests, 0);
    assert!(matches!(result, Err(StoreError::Backend(error)) if error.contains("local Store")));
    local
        .attach_sync_adapter(SyncMode::WriteThrough, Arc::new(RejectUnexpectedCommit))
        .unwrap();
    let result = local.claim_wire_delivery_after_ack(&selected, &tail, &runtime, &proof);
    assert!(matches!(result, Err(StoreError::Backend(error)) if error.contains("unadapted Store")));
    assert_eq!(local.list_wire_delivery_admissions().unwrap(), admissions);
    local.detach_sync_adapter().unwrap();
    assert_eq!(
        local
            .claim_wire_delivery_after_ack(&selected, &tail, &runtime, &proof)
            .unwrap(),
        WireQueueTailClaim::Claimed
    );
}

#[test]
fn remote_wire_queue_guard_arms_clears_and_prunes_through_the_local_owner_socket() {
    let served = serve(FerroStore::in_memory());
    let client = &served.client;
    let local = served.server.store();
    let (message, mut receipts) = client.send_wire(receipt_snapshot_args(1)).unwrap();
    let receipt = receipts.remove(0);
    let guard_key = doc::pair(receipt.recipient_id.as_str(), message.id.as_str());
    let initial_version = local.format_version().unwrap().unwrap();
    assert!(initial_version < crate::FORMAT_WITH_WIRE_QUEUE_GUARD);
    assert!(
        client
            .wire_queue_guard_evidence(&WireQueueGuardQuery::Pending)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        client.arm_wire_queue_guard(&receipt, false).unwrap(),
        WireQueueGuardArm::Inactive
    );
    assert_eq!(local.format_version().unwrap(), Some(initial_version));
    assert_eq!(
        client.arm_wire_queue_guard(&receipt, true).unwrap(),
        WireQueueGuardArm::Armed
    );
    assert_eq!(
        local.format_version().unwrap(),
        Some(crate::FORMAT_WITH_WIRE_QUEUE_GUARD)
    );
    assert_eq!(
        local.get_doc(doc::WIRE_QUEUE_GUARD, &guard_key).unwrap(),
        Some(serde_json::Value::Null)
    );
    assert!(client.wire_queue_guarded(&receipt).unwrap());
    let (requests, evidence) =
        served.requests(|client| client.wire_queue_guard_evidence(&WireQueueGuardQuery::Pending));
    assert_eq!(requests, 1);
    let evidence = evidence.unwrap();
    assert_eq!(evidence.len(), 1);
    assert_eq!(evidence[0].receipt, receipt);
    assert!(evidence[0].message_seq > 0);
    let mut other_recipient = receipt.clone();
    other_recipient.recipient_id = fl_core::ids::seq_iri(9104);
    let batch = [receipt.clone(), other_recipient];
    let (requests, guarded) = served.requests(|client| client.wire_queue_guarded_receipts(&batch));
    assert_eq!(requests, 1);
    assert_eq!(
        guarded.unwrap(),
        BTreeSet::from([(receipt.recipient_id.clone(), message.id.clone())])
    );
    let oversized = vec![receipt.clone(); fl_core::ferrowire::WIRE_QUEUE_GUARD_BATCH_LIMIT + 1];
    let (requests, result) =
        served.requests(|client| client.wire_queue_guarded_receipts(&oversized));
    assert_eq!(requests, 0);
    assert!(result.is_err());
    let (requests, result) = served.requests(|client| client.wire_queue_guarded_receipts(&[]));
    assert_eq!(requests, 0);
    assert!(result.unwrap().is_empty());
    assert_eq!(
        client.arm_wire_queue_guard(&receipt, false).unwrap(),
        WireQueueGuardArm::AlreadyGuarded
    );
    let mut stale = receipt.clone();
    stale.updated_at = At::from_unix_millis(2);
    assert!(
        !client
            .clear_wire_queue_guard_after_no_spawn(&stale)
            .unwrap()
    );
    assert!(
        client
            .clear_wire_queue_guard_after_no_spawn(&receipt)
            .unwrap()
    );
    assert!(!client.wire_queue_guarded(&receipt).unwrap());
    assert_eq!(
        client.arm_wire_queue_guard(&receipt, false).unwrap(),
        WireQueueGuardArm::Armed
    );
    client
        .update_wire_receipt(
            &message.id,
            &receipt.recipient_name,
            DeliveryStatus::Acked,
            false,
            At::from_unix_millis(3),
        )
        .unwrap()
        .unwrap();
    assert!(
        !client
            .clear_wire_queue_guard_after_no_spawn(&receipt)
            .unwrap()
    );
    assert_eq!(client.prune_wire(At::from_unix_millis(4)).unwrap(), 1);
    assert!(client.get_wire_message(&message.id).unwrap().is_none());
    assert!(!client.wire_queue_guarded(&receipt).unwrap());
    assert_eq!(
        local.format_version().unwrap(),
        Some(crate::FORMAT_WITH_WIRE_QUEUE_GUARD)
    );
}

#[test]
fn wire_receipt_snapshot_preserves_classification_and_sequences_across_stores() {
    let tmp = tempfile::tempdir().unwrap();
    check_wire_receipt_snapshot(&fl_core::MemStore::default());
    check_wire_receipt_snapshot(
        &crate::RedbStore::open(&tmp.path().join("snapshot.redb")).unwrap(),
    );
    check_wire_receipt_snapshot(&FerroStore::in_memory());
    let served = serve(FerroStore::in_memory());
    let remote = crate::AnyStore::from(served.client);
    assert!(remote.is_remote());
    check_wire_receipt_snapshot(&remote);
}

#[test]
fn receipt_snapshot_classifies_each_message_with_changed_exact_keys_once() {
    let source = fl_core::MemStore::default();
    let pending = |at| {
        let (_, mut receipts) = source.send_wire(receipt_snapshot_args(at)).unwrap();
        receipts.pop().unwrap()
    };
    let changed = pending(1);
    let mut other_recipient = changed.clone();
    other_recipient.recipient_id = fl_core::ids::seq_iri(201);
    let mut acked = changed.clone();
    acked.status = DeliveryStatus::Acked;
    let mut other_acked = acked.clone();
    other_acked.recipient_id = other_recipient.recipient_id.clone();
    let identical = pending(2);
    let distinct = pending(3);
    let mut distinct_acked = distinct.clone();
    distinct_acked.recipient_id = fl_core::ids::seq_iri(202);
    distinct_acked.status = DeliveryStatus::Acked;
    let singleton = pending(4);
    let rows = [
        changed.clone(),
        identical.clone(),
        distinct,
        other_recipient,
        other_acked,
        identical,
        distinct_acked,
        acked,
        singleton,
    ]
    .into_iter()
    .zip(1_u64..)
    .map(|(receipt, sequence)| (sequence, receipt))
    .collect::<Vec<_>>();

    let mut classified = Vec::new();
    let snapshot = WireReceiptSnapshot::capture(rows.clone(), |id| {
        classified.push(id.clone());
        Ok(true)
    })
    .unwrap();
    assert_eq!(
        classified.as_slice(),
        std::slice::from_ref(&changed.message_id)
    );
    assert_eq!(snapshot.rows, rows);
    assert_eq!(snapshot.tree_messages, [changed.message_id].into());
}

#[test]
fn redb_receipt_snapshot_decodes_only_bodies_needed_for_projection() {
    let tmp = tempfile::tempdir().unwrap();
    let store = crate::RedbStore::open(&tmp.path().join("snapshot.redb")).unwrap();
    let (legacy, _) = store.send_wire(receipt_snapshot_args(1)).unwrap();
    let (mut tree, mut receipts) = fl_core::MemStore::default()
        .send_wire(receipt_snapshot_args(2))
        .unwrap();
    tree.to = WireAddress::parse("@tree:ops/tester").unwrap();
    let pending = receipts.pop().unwrap();
    let mut acked = pending.clone();
    acked.status = DeliveryStatus::Acked;
    acked.acked_at = Some(acked.updated_at.clone());
    assert!(
        store
            .import_wire_batch(std::slice::from_ref(&tree), &[pending, acked])
            .unwrap()
            .is_clean()
    );
    let raw = store.wire_receipts_after(0).unwrap();
    assert_eq!(raw.len(), 3);
    assert!(store.wire_receipt_snapshot_after(0).is_ok());

    let corrupt_body = |message: &WireMessage| {
        let tx = store.db.begin_write().unwrap();
        {
            let mut messages = tx.open_table(crate::ferrowire::WIRE_MESSAGES).unwrap();
            messages.insert(message.id.as_str(), "bad JSON").unwrap();
        }
        tx.commit().unwrap();
    };
    corrupt_body(&legacy);
    assert_eq!(store.wire_receipts_after(0).unwrap(), raw);
    assert!(
        store.wire_receipt_snapshot_after(0).is_ok(),
        "a singleton corrupt body must not obstruct valid repeated receipts"
    );

    corrupt_body(&tree);
    assert_eq!(store.wire_receipts_after(0).unwrap(), raw);
    assert!(
        store.wire_receipt_snapshot_after(0).is_err(),
        "failed classification of a changed repeated receipt must stop catch-up"
    );
    assert!(
        store.wire_receipt_snapshot_after(2).is_ok(),
        "a cursor that leaves only the final receipt needs no body classification"
    );
}

#[test]
fn acked_receipts_and_direct_name_matches_ask_for_no_redirect() {
    let store = FerroStore::in_memory();
    register(&store, "Alice");
    send(&store, "alice", "first", 10);
    let served = serve(store);
    let unread = |client: &FerroStore| {
        client
            .list_wire_inbox(&WireFilter {
                recipient: Some("alice".into()),
                unread_only: true,
                ..WireFilter::default()
            })
            .unwrap()
            .len()
    };
    let (base, listed) = served.requests(unread);
    assert_eq!(listed, 1);

    // One more message, with receipts under five ids this store does not
    // hold: one pending that matches Alice by name, four acked or expired.
    let second = send(&served.client, "alice", "second", 20);
    let mut extra = vec![receipt(
        &second,
        "urn:x:alice-elsewhere",
        "alice",
        DeliveryStatus::Pending,
    )];
    for (i, status) in [
        DeliveryStatus::Acked,
        DeliveryStatus::Acked,
        DeliveryStatus::Expired,
        DeliveryStatus::Acked,
    ]
    .into_iter()
    .enumerate()
    {
        extra.push(receipt(
            &second,
            &format!("urn:x:gone-{i}"),
            "alice",
            status,
        ));
    }
    import(&served.client, &extra);

    let (now, listed) = served.requests(unread);
    assert_eq!(listed, 3);
    // The only new read is the second message itself: no id lookup for the
    // name match, none for an acked or expired receipt.
    assert_eq!(now, base + 1, "base {base}, now {now}");
}

#[test]
fn an_ack_by_name_asks_for_no_redirect_for_a_direct_name_match() {
    let store = FerroStore::in_memory();
    register(&store, "Alice");
    register(&store, "Bob");
    // Alice's own receipt: its id is the one the query resolved to.
    let own = send(&store, "alice", "own", 10);
    // Bob's message, and a receipt that names Alice under an id this store
    // does not hold. `urn:a:` sorts before the store's `urn:uuid:` ids, so
    // it is the first receipt of the message the ack looks at.
    let named = send(&store, "bob", "named", 11);
    // Exercise the generic remote write body, where lookups cost extra requests.
    use super::tests_auth::{Net, psk_auth};
    let server = Net::Ws.serve(store, psk_auth());
    let served = Served {
        client: Net::Ws.psk_client(server.local_addr()),
        server,
        _dir: None,
    };
    import(
        &served.client,
        &[receipt(
            &named,
            "urn:a:alice-elsewhere",
            "alice",
            DeliveryStatus::Pending,
        )],
    );
    let ack = |msg: &WireMessage| {
        let id = msg.id.clone();
        move |client: &FerroStore| {
            client
                .update_wire_receipt(
                    &id,
                    "alice",
                    DeliveryStatus::Acked,
                    false,
                    At::from_unix_millis(30),
                )
                .unwrap()
                .expect("a receipt")
        }
    };
    let (own_cost, acked) = served.requests(ack(&own));
    assert_eq!(acked.status, DeliveryStatus::Acked);
    let (named_cost, acked) = served.requests(ack(&named));
    assert_eq!(acked.recipient_id.as_str(), "urn:a:alice-elsewhere");
    assert_eq!(acked.status, DeliveryStatus::Acked);
    // The name match costs no more than the agent's own id, whose lookup the
    // query itself already made.
    assert_eq!(named_cost, own_cost);
}

#[test]
fn wire_queue_retention_rejects_raw_writes_and_redacts_sync_without_sequence_gaps() {
    use super::{SyncAdapter, SyncBatch, SyncMode, SyncOp};
    use fl_core::StoreError;
    use fl_core::ferrowire::WireQueueGuardEvidence;
    use fl_core::ids::{RevisionId, seq_iri};
    use fl_core::wire_queue_retention::{
        WireQueueReceiptPin, WireQueueRetentionOp as Op, WireQueueRetentionResult,
    };
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Capture(Mutex<Vec<SyncBatch>>);

    impl SyncAdapter for Capture {
        fn name(&self) -> &str {
            "wire-retention-fixture"
        }

        fn on_commit(&self, batch: &SyncBatch) -> Result<(), StoreError> {
            self.0.lock().unwrap().push(batch.clone());
            Ok(())
        }
    }

    let capture = Arc::new(Capture::default());
    let store = FerroStore::in_memory()
        .with_sync_adapter(SyncMode::WriteThrough, capture.clone())
        .unwrap();
    register(&store, "Recipient");
    let message = send(&store, "recipient", "retained", 2);
    let receipt = store.list_wire_receipts(&message.id).unwrap().remove(0);
    assert_eq!(
        store.arm_wire_queue_guard(&receipt, true).unwrap(),
        WireQueueGuardArm::Armed
    );
    let proof = WireQueueGuardEvidence {
        receipt: receipt.clone(),
        message_seq: store.wire_messages_after(0).unwrap()[0].0,
    };
    let pin = WireQueueReceiptPin::from_evidence("recipient".into(), &proof);
    let term = RevisionId(seq_iri(10));
    let begin = Op::Begin {
        previous: None,
        term: term.clone(),
    };
    let pin_op = Op::Pin {
        term: term.clone(),
        pin: pin.clone(),
        expected: receipt.clone(),
    };
    let observe = Op::Observe {
        term: term.clone(),
        pin,
    };
    let expect = WireQueueRetentionResult::ExactReceipt(proof.clone());
    store.wire_queue_retention(&begin).unwrap();
    assert_eq!(store.wire_queue_retention(&pin_op).unwrap(), expect);
    let seq = store.synced_seq();
    assert_eq!(store.wire_queue_retention(&observe).unwrap(), expect);
    assert_eq!(store.wire_queue_retention(&pin_op).unwrap(), expect);
    assert_eq!(store.synced_seq(), seq);
    let refused = receipt_snapshot_args(90);
    assert!(matches!(
        store.send_wire_enrolled(refused.clone(), &term, refused.at.clone()),
        Err(StoreError::InvalidState(_))
    ));
    assert!(
        store
            .get_wire_message(refused.id.as_ref().unwrap())
            .unwrap()
            .is_none()
    );
    assert_eq!(store.synced_seq(), seq);
    store
        .put_doc("unrelated", "after-pin", &Value::Null)
        .unwrap();

    let replica = FerroStore::in_memory();
    let batches = capture.0.lock().unwrap().clone();
    assert!(batches.iter().all(|batch| batch.ops.iter().all(|op| {
        !matches!(
            op,
            SyncOp::PutDoc { collection, .. } | SyncOp::DeleteDoc { collection, .. }
                if collection == doc::WIRE_QUEUE_RETENTION
        )
    })));
    assert!(
        batches
            .iter()
            .any(|batch| batch.seq == seq && batch.ops.len() == 1)
    );
    assert_eq!(replica.apply_inbound(batches).unwrap(), seq + 1);
    assert!(
        replica
            .get_doc(doc::WIRE_QUEUE_RETENTION, doc::WIRE_QUEUE_RETENTION_STATE)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        replica.get_doc("unrelated", "after-pin").unwrap(),
        Some(Value::Null)
    );

    let key = doc::pair(receipt.recipient_id.as_str(), message.id.as_str());
    let ack = receipt.with_status_update(DeliveryStatus::Acked, false, At::from_unix_millis(3));
    let ack_json = json!(ack);
    assert!(store.put_doc(doc::WIRE_INBOX, &key, &ack_json).is_err());
    assert!(
        store
            .delete_doc(doc::WIRE_MESSAGES, message.id.as_str())
            .is_err()
    );
    assert!(
        store
            .transaction(|txn| txn.put_doc(doc::WIRE_INBOX, &key, &ack_json))
            .is_err()
    );
    assert!(
        store
            .transaction(|txn| txn.delete_doc(doc::WIRE_MESSAGES, message.id.as_str()))
            .is_err()
    );
    assert!(
        store
            .put_doc(doc::WIRE_MSG_SEQ, message.id.as_str(), &json!(292))
            .is_err()
    );
    assert_eq!(store.wire_queue_retention(&observe).unwrap(), expect);

    let inbound = |ops| SyncBatch { seq: seq + 2, ops };
    assert!(
        store
            .apply_inbound(vec![inbound(vec![SyncOp::DeleteDoc {
                collection: doc::WIRE_MSG_SEQ.into(),
                id: message.id.to_string(),
            }])])
            .is_err()
    );
    let local = store
        .get_doc(doc::WIRE_QUEUE_RETENTION, doc::WIRE_QUEUE_RETENTION_STATE)
        .unwrap()
        .unwrap();
    let relay = Arc::new(Capture::default());
    replica
        .attach_sync_adapter(SyncMode::WriteThrough, relay.clone())
        .unwrap();
    let fake_pin = SyncOp::PutDoc {
        collection: doc::WIRE_QUEUE_RETENTION.into(),
        id: doc::WIRE_QUEUE_RETENTION_STATE.into(),
        doc: local.clone(),
    };
    replica
        .apply_sync_batches(vec![inbound(vec![fake_pin.clone()])], false)
        .unwrap();
    let relayed = relay.0.lock().unwrap();
    assert_eq!(relayed.len(), 1);
    assert_eq!(relayed[0].seq, seq + 2);
    assert!(matches!(
        relayed[0].ops.as_slice(),
        [SyncOp::DeleteDoc { collection, .. }] if collection == doc::SCHEMA_COLLECTION
    ));
    assert!(
        replica
            .get_doc(doc::WIRE_QUEUE_RETENTION, doc::WIRE_QUEUE_RETENTION_STATE)
            .unwrap()
            .is_none()
    );

    store
        .apply_inbound(vec![inbound(vec![
            fake_pin,
            SyncOp::PutDoc {
                collection: doc::WIRE_INBOX.into(),
                id: key,
                doc: ack_json,
            },
        ])])
        .unwrap();
    assert_eq!(
        store
            .get_doc(doc::WIRE_QUEUE_RETENTION, doc::WIRE_QUEUE_RETENTION_STATE)
            .unwrap(),
        Some(local)
    );
    assert_eq!(
        store.wire_queue_retention(&observe).unwrap(),
        WireQueueRetentionResult::ExactReceipt(WireQueueGuardEvidence {
            receipt: ack,
            message_seq: proof.message_seq,
        })
    );
    assert_eq!(store.prune_wire(At::from_unix_millis(10)).unwrap(), 0);
}

#[test]
fn wire_send_enrollment_refuses_remote_without_a_request() {
    use fl_core::StoreError;
    use fl_core::ids::{RevisionId, seq_iri};
    use fl_core::wire_queue_retention::{WireQueueRetentionOp, WireQueueRetentionResult};

    let store = FerroStore::in_memory();
    let seed = send(&store, "ferris", "activate queue retention", 1);
    let receipt = store.list_wire_receipts(&seed.id).unwrap().remove(0);
    assert_eq!(
        store.arm_wire_queue_guard(&receipt, true).unwrap(),
        WireQueueGuardArm::Armed
    );
    let term = RevisionId(seq_iri(42));
    assert_eq!(
        store
            .wire_queue_retention(&WireQueueRetentionOp::Begin {
                previous: None,
                term: term.clone()
            })
            .unwrap(),
        WireQueueRetentionResult::Applied,
    );
    let served = serve(store);
    let args = receipt_snapshot_args(2);
    let (requests, outcome) =
        served.requests(|client| client.send_wire_enrolled(args.clone(), &term, args.at.clone()));
    assert_eq!(requests, 0);
    assert!(matches!(outcome, Err(StoreError::InvalidState(_))));
    assert!(
        served
            .client
            .get_wire_message(args.id.as_ref().unwrap())
            .unwrap()
            .is_none()
    );
}

fn seed_wire_send_enrollment_pruned_gap(store: &impl MessageStore) {
    let mut first = None;
    let mut second_to_last = None;
    for index in 1..=11 {
        let (message, mut receipts) = store.send_wire(receipt_snapshot_args(index)).unwrap();
        match index {
            1 => first = receipts.pop(),
            10 => second_to_last = Some(message.id),
            _ => (),
        }
    }
    store
        .update_wire_receipt(
            &second_to_last.unwrap(),
            "recipient",
            DeliveryStatus::Acked,
            false,
            At::from_unix_millis(20),
        )
        .unwrap()
        .unwrap();
    assert_eq!(store.prune_wire(At::from_unix_millis(25)).unwrap(), 1);
    assert_eq!(
        store.arm_wire_queue_guard(&first.unwrap(), true).unwrap(),
        WireQueueGuardArm::Armed
    );
}

fn check_wire_send_enrollment_pruned_gap<T: PartialEq>(
    store: &impl MessageStore,
    stored_state: impl Fn() -> T,
) {
    use fl_core::ids::{RevisionId, seq_iri};
    use fl_core::wire_queue_retention::{WireQueueRetentionOp, WireQueueRetentionResult};

    let term = RevisionId(seq_iri(42));
    assert_eq!(
        store
            .wire_queue_retention(&WireQueueRetentionOp::Begin {
                previous: None,
                term: term.clone(),
            })
            .unwrap(),
        WireQueueRetentionResult::Applied
    );
    let before = stored_state();
    let messages = store.wire_messages_after(0).unwrap();
    let receipts = store.wire_receipts_after(0).unwrap();
    let expected = [1, 2, 3, 4, 5, 6, 7, 8, 9, 11];
    assert!(messages.iter().map(|(key, _)| *key).eq(expected));
    assert!(receipts.iter().map(|(key, _)| *key).eq(expected));

    let refused = receipt_snapshot_args(30);
    let id = refused.id.clone().unwrap();
    assert!(matches!(
        store.send_wire_enrolled(refused, &term, At::from_unix_millis(30)),
        Err(fl_core::StoreError::Decode(detail)) if detail.contains("journal sequence")
    ));
    assert!(store.get_wire_message(&id).unwrap().is_none());
    assert!(store.list_wire_delivery_admissions().unwrap().is_empty());
    assert_eq!(store.wire_messages_after(0).unwrap(), messages);
    assert_eq!(store.wire_receipts_after(0).unwrap(), receipts);
    assert!(
        stored_state() == before,
        "refused enrollment changed stored state"
    );
}

#[test]
fn wire_send_enrollment_rejects_gap_below_either_journal_maximum_on_both_backends() {
    let dir = tempfile::tempdir().unwrap();
    for (index, counter) in [doc::NEXT_WIRE_MSG_SEQ, doc::NEXT_WIRE_RCPT_SEQ]
        .into_iter()
        .enumerate()
    {
        let path = dir.path().join(format!("{counter}.fls"));
        {
            let ferro = FerroStore::open(&path).unwrap();
            seed_wire_send_enrollment_pruned_gap(&ferro);
            ferro
                .put_doc(doc::META, counter, &serde_json::json!(9))
                .unwrap();
        }
        assert!(super::wal_length_on_disk(&path) > 0);
        let ferro = FerroStore::open(&path).unwrap();
        assert_eq!(
            ferro.get_doc(doc::META, counter).unwrap(),
            Some(serde_json::json!(9))
        );
        for log in [doc::WIRE_MSG_LOG, doc::WIRE_RCPT_LOG] {
            assert!(ferro.get_doc(log, "10").unwrap().is_none());
        }
        check_wire_send_enrollment_pruned_gap(&ferro, || std::fs::read(&path).unwrap());

        let path = dir.path().join(format!("{counter}.redb"));
        {
            let redb = crate::RedbStore::open(&path).unwrap();
            seed_wire_send_enrollment_pruned_gap(&redb);
            let tx = redb.db.begin_write().unwrap();
            tx.open_table(crate::META)
                .unwrap()
                .insert(counter, 9)
                .unwrap();
            tx.commit().unwrap();
        }
        let redb = crate::RedbStore::open(&path).unwrap();
        let read_counters = || {
            let tx = redb.db.begin_read().unwrap();
            let meta = tx.open_table(crate::META).unwrap();
            [doc::NEXT_WIRE_MSG_SEQ, doc::NEXT_WIRE_RCPT_SEQ]
                .map(|key| meta.get(key).unwrap().unwrap().value())
        };
        assert_eq!(read_counters()[index], 9);
        {
            let tx = redb.db.begin_read().unwrap();
            for log in [
                crate::ferrowire::WIRE_MSG_LOG,
                crate::ferrowire::WIRE_RCPT_LOG,
            ] {
                assert!(tx.open_table(log).unwrap().get(10).unwrap().is_none());
            }
        }
        check_wire_send_enrollment_pruned_gap(&redb, read_counters);
    }
}

fn check_wire_send_enrollment_orphan_inbox(
    store: &impl MessageStore,
    insert: impl FnOnce(&DeliveryReceipt),
    remove: impl FnOnce(&DeliveryReceipt),
    warm_index: bool,
) {
    use fl_core::ids::{RevisionId, seq_iri};
    use fl_core::wire_queue_retention::{WireQueueRetentionOp, WireQueueRetentionResult};

    let (_, mut receipts) = store.send_wire(receipt_snapshot_args(1)).unwrap();
    let seed = receipts.remove(0);
    assert_eq!(
        store.arm_wire_queue_guard(&seed, true).unwrap(),
        WireQueueGuardArm::Armed
    );
    let term = RevisionId(seq_iri(42));
    assert_eq!(
        store
            .wire_queue_retention(&WireQueueRetentionOp::Begin {
                previous: None,
                term: term.clone(),
            })
            .unwrap(),
        WireQueueRetentionResult::Applied
    );
    if warm_index {
        let warm = receipt_snapshot_args(2);
        store
            .send_wire_enrolled(warm.clone(), &term, warm.at)
            .unwrap();
    }

    let args = receipt_snapshot_args(30);
    let id = args.id.clone().unwrap();
    let orphan = DeliveryReceipt {
        message_id: id.clone(),
        // A legacy composite key may contain a separator within its recipient ID.
        recipient_id: Iri::parse("urn:fixture:old\u{001f}recipient").unwrap(),
        recipient_name: "unselected".into(),
        ..seed
    };
    insert(&orphan);

    let messages = store.wire_messages_after(0).unwrap();
    let receipts = store.wire_receipts_after(0).unwrap();
    let admissions = store.list_wire_delivery_admissions().unwrap();
    assert!(matches!(
        store.send_wire_enrolled(args.clone(), &term, args.at.clone()),
        Err(fl_core::StoreError::Decode(detail)) if detail.contains("preexisting Inbox receipt")
    ));
    assert!(store.get_wire_message(&id).unwrap().is_none());
    assert_eq!(store.wire_messages_after(0).unwrap(), messages);
    assert_eq!(store.wire_receipts_after(0).unwrap(), receipts);
    assert_eq!(store.list_wire_delivery_admissions().unwrap(), admissions);

    remove(&orphan);
    let accepted = store
        .send_wire_enrolled(args.clone(), &term, args.at)
        .unwrap();
    assert_eq!(accepted.message.id, id);
    assert_eq!(accepted.message_seq, messages.last().unwrap().0 + 1);
    assert_eq!(accepted.receipts, store.list_wire_receipts(&id).unwrap());
    assert_eq!(accepted.receipts.len(), 1);
    assert_ne!(accepted.receipts[0].recipient_id, orphan.recipient_id);
}

#[test]
fn wire_send_enrollment_rejects_orphan_inbox_for_an_unselected_recipient_on_both_backends() {
    for warm_index in [false, true] {
        let ferro = FerroStore::in_memory();
        check_wire_send_enrollment_orphan_inbox(
            &ferro,
            |receipt| {
                let key = doc::pair(receipt.recipient_id.as_str(), receipt.message_id.as_str());
                ferro
                    .put_doc(doc::WIRE_INBOX, &key, &serde_json::json!(receipt))
                    .unwrap();
            },
            |receipt| {
                let key = doc::pair(receipt.recipient_id.as_str(), receipt.message_id.as_str());
                ferro.delete_doc(doc::WIRE_INBOX, &key).unwrap();
            },
            warm_index,
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let redb = crate::RedbStore::open(&dir.path().join("wire.redb")).unwrap();
    check_wire_send_enrollment_orphan_inbox(
        &redb,
        |receipt| {
            let tx = redb.db.begin_write().unwrap();
            let value = serde_json::to_string(receipt).unwrap();
            tx.open_table(crate::ferrowire::WIRE_INBOX)
                .unwrap()
                .insert(
                    (receipt.recipient_id.as_str(), receipt.message_id.as_str()),
                    value.as_str(),
                )
                .unwrap();
            tx.commit().unwrap();
        },
        |receipt| {
            let tx = redb.db.begin_write().unwrap();
            tx.open_table(crate::ferrowire::WIRE_INBOX)
                .unwrap()
                .remove((receipt.recipient_id.as_str(), receipt.message_id.as_str()))
                .unwrap();
            tx.commit().unwrap();
        },
        false,
    );
}

#[test]
fn wire_inbox_key_index_disambiguates_a_legacy_composite_suffix() {
    use super::state::Docs;
    use std::sync::Arc;

    let mut docs = Docs::default();
    let recipient = "urn:fixture:recipient";
    let target = "urn:fixture:new-message";
    let other_message = doc::pair("urn:fixture:other-message", target);
    docs.insert(
        doc::WIRE_INBOX.into(),
        doc::pair(recipient, &other_message),
        Arc::new(serde_json::json!({"message_id": other_message})),
    );
    assert!(!docs.wire_inbox_contains_message(target));
    assert!(docs.wire_inbox_contains_message(&other_message));

    let target_key = doc::pair("urn:fixture:old\u{001f}recipient", target);
    docs.insert(
        doc::WIRE_INBOX.into(),
        target_key.clone(),
        Arc::new(serde_json::json!({"message_id": target})),
    );
    let prior = docs.clone();
    docs.remove(doc::WIRE_INBOX, &target_key);
    assert!(!docs.wire_inbox_contains_message(target));
    assert!(prior.wire_inbox_contains_message(target));
}

fn check_wire_send_enrollment_orphan_journal<T: PartialEq>(
    store: &impl MessageStore,
    forward: bool,
    write: impl Fn(u64, Option<&serde_json::Value>),
    stored_state: impl Fn() -> T,
) {
    use fl_core::ids::{RevisionId, seq_iri};
    use fl_core::wire_queue_retention::{WireQueueRetentionOp, WireQueueRetentionResult};

    let (_, mut receipts) = store.send_wire(receipt_snapshot_args(1)).unwrap();
    let seed = receipts.remove(0);
    for index in 2..=3 {
        store.send_wire(receipt_snapshot_args(index)).unwrap();
    }
    assert_eq!(
        store.arm_wire_queue_guard(&seed, true).unwrap(),
        WireQueueGuardArm::Armed
    );
    let term = RevisionId(seq_iri(42));
    assert_eq!(
        store
            .wire_queue_retention(&WireQueueRetentionOp::Begin {
                previous: None,
                term: term.clone(),
            })
            .unwrap(),
        WireQueueRetentionResult::Applied
    );

    let args = receipt_snapshot_args(30);
    let id = args.id.as_ref().unwrap();
    let orphan = if forward {
        serde_json::json!(id.as_str())
    } else {
        let mut row = serde_json::json!(seed);
        // Receipt replay normalizes IRI values before checking envelope ownership.
        row["message_id"] = serde_json::json!(id.as_str().to_ascii_uppercase());
        row
    };
    let refuse = |expected: &str| {
        let before = stored_state();
        assert!(matches!(
            store.send_wire_enrolled(args.clone(), &term, args.at.clone()),
            Err(fl_core::StoreError::Decode(detail)) if detail.contains(expected)
        ));
        assert!(store.get_wire_message(id).unwrap().is_none());
        assert!(store.list_wire_delivery_admissions().unwrap().is_empty());
        assert!(
            stored_state() == before,
            "refused enrollment changed stored state"
        );
    };

    write(2, Some(&orphan));
    write(3, Some(&orphan));
    refuse("preexisting journal reference");
    // Changing one retained row must update a warm index and retain the other
    // reference, including across the malformed-row transition.
    write(2, Some(&serde_json::json!("malformed")));
    refuse("malformed journal row");
    write(2, None);
    refuse("preexisting journal reference");
    write(3, None);

    let accepted = store
        .send_wire_enrolled(args.clone(), &term, args.at.clone())
        .unwrap();
    assert_eq!(&accepted.message.id, id);
    assert_eq!(accepted.message_seq, 4);
    assert_eq!(store.list_wire_receipts(id).unwrap(), accepted.receipts);
    assert_eq!(
        store.wire_receipts_after(3).unwrap(),
        [(4, accepted.receipts[0].clone())]
    );
}

#[test]
fn wire_send_enrollment_rejects_orphan_and_malformed_journal_rows_on_both_backends() {
    for forward in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wire.fls");
        let ferro = FerroStore::open(&path).unwrap();
        let collection = if forward {
            doc::WIRE_MSG_LOG
        } else {
            doc::WIRE_RCPT_LOG
        };
        check_wire_send_enrollment_orphan_journal(
            &ferro,
            forward,
            |key, row| {
                let key = doc::key_u64(key);
                match row {
                    Some(row) => {
                        ferro.put_doc(collection, &key, row).unwrap();
                    }
                    None => {
                        ferro.delete_doc(collection, &key).unwrap();
                    }
                }
            },
            || std::fs::read(&path).unwrap(),
        );

        let path = dir.path().join("wire.redb");
        let redb = crate::RedbStore::open(&path).unwrap();
        let log = if forward {
            crate::ferrowire::WIRE_MSG_LOG
        } else {
            crate::ferrowire::WIRE_RCPT_LOG
        };
        let read_journals = || {
            use redb::ReadableTable;
            let tx = redb.db.begin_read().unwrap();
            let copy = |log: redb::TableDefinition<u64, &str>| {
                let tab = tx.open_table(log).unwrap();
                tab.iter()
                    .unwrap()
                    .map(|row| {
                        let (key, value) = row.unwrap();
                        (key.value(), value.value().to_string())
                    })
                    .collect::<Vec<_>>()
            };
            let meta = tx.open_table(crate::META).unwrap();
            (
                copy(crate::ferrowire::WIRE_MSG_LOG),
                copy(crate::ferrowire::WIRE_RCPT_LOG),
                [doc::NEXT_WIRE_MSG_SEQ, doc::NEXT_WIRE_RCPT_SEQ]
                    .map(|key| meta.get(key).unwrap().unwrap().value()),
            )
        };
        check_wire_send_enrollment_orphan_journal(
            &redb,
            forward,
            |key, row| {
                let tx = redb.db.begin_write().unwrap();
                {
                    let mut tab = tx.open_table(log).unwrap();
                    match row {
                        Some(row) => {
                            let value = if forward {
                                row.as_str().unwrap().to_string()
                            } else {
                                row.to_string()
                            };
                            tab.insert(key, value.as_str()).unwrap();
                        }
                        None => {
                            tab.remove(key).unwrap();
                        }
                    }
                }
                tx.commit().unwrap();
            },
            read_journals,
        );
    }
}

fn pin_receipt(
    store: &FerroStore,
    receipt: &DeliveryReceipt,
) -> (
    fl_core::wire_queue_retention::WireQueueRetentionOp,
    fl_core::ferrowire::WireQueueGuardEvidence,
) {
    use fl_core::ferrowire::WireQueueGuardEvidence;
    use fl_core::ids::{RevisionId, seq_iri};
    use fl_core::wire_queue_retention::{
        WireQueueReceiptPin, WireQueueRetentionOp as Op, WireQueueRetentionResult,
    };

    assert_eq!(
        store.arm_wire_queue_guard(receipt, true).unwrap(),
        WireQueueGuardArm::Armed
    );
    let proof = WireQueueGuardEvidence {
        receipt: receipt.clone(),
        message_seq: store
            .wire_messages_after(0)
            .unwrap()
            .into_iter()
            .find(|(_, message)| message.id == receipt.message_id)
            .unwrap()
            .0,
    };
    let term = RevisionId(seq_iri(25));
    let pin = WireQueueReceiptPin::from_evidence(receipt.recipient_name.clone(), &proof);
    store
        .wire_queue_retention(&Op::Begin {
            previous: None,
            term: term.clone(),
        })
        .unwrap();
    assert_eq!(
        store
            .wire_queue_retention(&Op::Pin {
                term: term.clone(),
                pin: pin.clone(),
                expected: receipt.clone(),
            })
            .unwrap(),
        WireQueueRetentionResult::ExactReceipt(proof.clone())
    );
    (Op::Observe { term, pin }, proof)
}

pub(super) fn pin_fixture_receipt(store: &FerroStore) {
    register(store, "Recipient");
    let message = send(store, "recipient", "private reservation", 2);
    let receipt = store.list_wire_receipts(&message.id).unwrap().remove(0);
    pin_receipt(store, &receipt);
}

#[test]
fn wire_queue_retention_uses_the_original_raw_inbox_ids() {
    use super::{SyncBatch, SyncOp};
    use fl_core::ids::MessageId;
    use fl_core::wire_queue_retention::WireQueueRetentionResult;
    use serde_json::json;

    let store = FerroStore::in_memory();
    let message = send(&store, "recipient", "raw inbox", 2);
    let recipient = register(&store, "Recipient");
    let pending = receipt(
        &message,
        &format!("{}\u{1f}urn:agent:tail", recipient.id),
        "recipient",
        DeliveryStatus::Pending,
    );
    import(&store, std::slice::from_ref(&pending));
    let (observe, proof) = pin_receipt(&store, &pending);
    let key = doc::pair(pending.recipient_id.as_str(), message.id.as_str());
    let ack = pending.with_status_update(DeliveryStatus::Acked, false, At::from_unix_millis(60));

    assert!(store.put_doc(doc::WIRE_INBOX, &key, &json!(ack)).is_err());
    assert!(store.delete_doc(doc::WIRE_INBOX, &key).is_err());
    assert!(
        store
            .transaction(|txn| txn.put_doc(doc::WIRE_INBOX, &key, &json!(ack)))
            .is_err()
    );
    assert!(
        store
            .transaction(|txn| txn.delete_doc(doc::WIRE_INBOX, &key))
            .is_err()
    );
    let mut other_message = message;
    other_message.id =
        MessageId(Iri::parse(&format!("urn:agent:tail\u{1f}{}", other_message.id)).unwrap());
    let alternate = receipt(
        &other_message,
        recipient.id.as_str(),
        "recipient",
        DeliveryStatus::Acked,
    );
    assert_eq!(
        doc::pair(alternate.recipient_id.as_str(), other_message.id.as_str()),
        key
    );
    let args = SendWireArgs {
        id: Some(other_message.id.clone()),
        sender_id: None,
        sender_name: "jarvis".into(),
        sender_host: None,
        to: WireAddress::AgentName(recipient.name_key),
        kind: MessageKind::Mail,
        urgency: MessageUrgency::Normal,
        durable: false,
        subject: "colliding send".into(),
        body: "body".into(),
        reply_to: None,
        thread_id: None,
        deadline_at: None,
        at: At::from_unix_millis(55),
    };
    let seq_before = store.stats().unwrap().last_seq;
    let send_error = store.send_wire(args.clone()).unwrap_err();
    let send_once_error = store.send_wire_once_awaiting_daemon(args).unwrap_err();
    for error in [send_error, send_once_error] {
        assert!(
            error
                .to_string()
                .contains("Wire receipt does not match its Inbox key")
        );
    }
    assert_eq!(store.stats().unwrap().last_seq, seq_before);
    assert!(store.get_wire_message(&other_message.id).unwrap().is_none());
    assert_eq!(
        store.wire_queue_retention(&observe).unwrap(),
        WireQueueRetentionResult::ExactReceipt(proof.clone())
    );

    let report = store
        .import_wire_batch(&[other_message], std::slice::from_ref(&alternate))
        .unwrap();
    assert_eq!(report.imported_messages, 1);
    assert_eq!(report.imported_receipts, 0);

    let seq = store.stats().unwrap().last_seq + 1;
    let put_inbox = |doc| SyncOp::PutDoc {
        collection: doc::WIRE_INBOX.into(),
        id: key.clone(),
        doc,
    };
    assert!(
        store
            .apply_inbound(vec![SyncBatch {
                seq,
                ops: vec![put_inbox(json!(alternate))],
            }])
            .is_err()
    );
    assert_eq!(
        store.wire_queue_retention(&observe).unwrap(),
        WireQueueRetentionResult::ExactReceipt(proof.clone())
    );

    store
        .apply_inbound(vec![SyncBatch {
            seq,
            ops: vec![put_inbox(json!(ack))],
        }])
        .unwrap();
    assert_eq!(
        store.wire_queue_retention(&observe).unwrap(),
        WireQueueRetentionResult::ExactReceipt(fl_core::ferrowire::WireQueueGuardEvidence {
            receipt: ack,
            ..proof
        })
    );
}

#[test]
fn wire_queue_retention_preserves_the_sequence_allocator_and_held_slot() {
    use super::{SyncBatch, SyncOp};
    use fl_core::wire_queue_retention::WireQueueRetentionResult;
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let store = FerroStore::open(dir.path().join("retention.fls")).unwrap();
    register(&store, "Recipient");
    let held = send(&store, "recipient", "held", 2);
    let pending = store.list_wire_receipts(&held.id).unwrap().remove(0);
    let (observe, proof) = pin_receipt(&store, &pending);
    let unrelated = send(&store, "recipient", "unrelated", 3);
    let counter = |value| SyncOp::PutDoc {
        collection: doc::META.into(),
        id: doc::NEXT_WIRE_MSG_SEQ.into(),
        doc: json!(value),
    };
    let alias = SyncOp::PutDoc {
        collection: doc::WIRE_MSG_SEQ.into(),
        id: unrelated.id.to_string(),
        doc: json!(proof.message_seq),
    };

    assert!(
        store
            .put_doc(doc::META, doc::NEXT_WIRE_MSG_SEQ, &json!(0))
            .is_err()
    );
    assert!(store.delete_doc(doc::META, doc::NEXT_WIRE_MSG_SEQ).is_err());
    assert!(
        store
            .put_doc(
                doc::WIRE_MSG_SEQ,
                unrelated.id.as_str(),
                &json!(proof.message_seq),
            )
            .is_err()
    );
    let next = store.stats().unwrap().last_seq + 1;
    for ops in [
        vec![counter(0)],
        vec![alias],
        vec![
            counter(proof.message_seq + 5),
            counter(proof.message_seq + 2),
        ],
    ] {
        assert!(
            store
                .apply_inbound(vec![SyncBatch { seq: next, ops }])
                .is_err()
        );
        assert_eq!(store.stats().unwrap().last_seq, next - 1);
    }

    store
        .apply_inbound(vec![SyncBatch {
            seq: next,
            ops: vec![counter(proof.message_seq + 5)],
        }])
        .unwrap();
    let later = send(&store, "recipient", "later", 4);
    assert_eq!(
        store.wire_messages_after(proof.message_seq + 5).unwrap(),
        vec![(proof.message_seq + 6, later)]
    );
    let imported = send(&FerroStore::in_memory(), "recipient", "typed import", 5);
    assert_eq!(
        store
            .import_wire_batch(&[imported], &[])
            .unwrap()
            .imported_messages,
        1
    );
    let served = serve(store);
    let remote = send(&served.client, "recipient", "remote send", 6);
    let store = served.server.store();
    for message in [unrelated, remote] {
        store
            .update_wire_receipt(
                &message.id,
                "recipient",
                DeliveryStatus::Acked,
                false,
                At::from_unix_millis(7),
            )
            .unwrap()
            .unwrap();
    }
    assert_eq!(store.prune_wire(At::from_unix_millis(10)).unwrap(), 2);
    assert_eq!(
        store.wire_messages_after(0).unwrap()[0],
        (proof.message_seq, held)
    );
    assert_eq!(
        store.wire_queue_retention(&observe).unwrap(),
        WireQueueRetentionResult::ExactReceipt(proof.clone())
    );

    store
        .with_write(|txn| {
            doc::put_json(
                txn,
                doc::WIRE_MSG_LOG,
                &doc::key_u64(proof.message_seq),
                &"urn:msg:wrong",
            )
        })
        .unwrap();
    assert!(store.wire_queue_retention(&observe).is_err());
    assert!(store.prune_wire(At::from_unix_millis(10)).is_err());
}
