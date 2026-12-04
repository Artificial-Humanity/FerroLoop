//! `list_wire_inbox` and `update_wire_receipt` match a receipt to an agent
//! directly when they can, and look up a redirect only when they cannot.

use super::{FerroStore, FerroStoreServer, doc};
use fl_core::agent::{AgentRecord, AgentRole, RegisterAgentArgs};
use fl_core::at::At;
use fl_core::ferrowire::{
    DeliveryReceipt, DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress,
    WireFilter, WireMessage,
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
    _dir: tempfile::TempDir,
}

fn serve(store: FerroStore) -> Served {
    let dir = tempfile::tempdir().unwrap();
    let sock: PathBuf = dir.path().join("s.sock");
    let server = FerroStoreServer::bind_unix(&sock, store).unwrap();
    let client = FerroStore::connect_uri(&format!("unix://{}", sock.display())).unwrap();
    Served {
        server,
        client,
        _dir: dir,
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

fn receipt_snapshot_args(at: u64) -> SendWireArgs {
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
    let served = serve(store);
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
