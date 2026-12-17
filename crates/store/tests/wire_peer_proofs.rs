use fl_core::at::At;
use fl_core::ferrowire::peer_sync::{MAX_SYNC_BATCH_ITEMS, PeerJournalPositions, PeerSyncJournal};
use fl_core::ferrowire::{
    DeliveryReceipt, DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress,
    WireMessage, WireQueueGuardArm,
};
use fl_core::ids::{MessageId, seq_iri};
use fl_core::mem::MemStore;
use fl_core::store::{AgentRegistry, MessageStore};
use fl_store::{
    RedbStore,
    ferrostore::{FerroStore, FerroStoreServer},
};

fn direct_mail(subject: &str) -> SendWireArgs {
    SendWireArgs {
        id: None,
        sender_id: None,
        sender_name: "fixture-sender".into(),
        sender_host: None,
        to: WireAddress::AgentName("fixture-recipient".into()),
        kind: MessageKind::Mail,
        urgency: MessageUrgency::Normal,
        durable: true,
        subject: subject.into(),
        body: "Private catch-up fixture.".into(),
        reply_to: None,
        thread_id: None,
        deadline_at: None,
        at: At::from_unix_millis(10),
    }
}

fn competing_attempt(
    source: &impl MessageStore,
) -> (WireMessage, Vec<DeliveryReceipt>, DeliveryReceipt) {
    let (ambiguous, guarded) = source
        .send_wire_awaiting_daemon(direct_mail("Competing receipt"))
        .unwrap();
    let mut competing = guarded[0].clone();
    competing.recipient_id = seq_iri(8100);
    competing.recipient_name = "Fixture-Recipient".into();

    source
        .import_wire_batch(&[], std::slice::from_ref(&competing))
        .unwrap();
    assert_eq!(
        source
            .wire_unattempted_delivery_proofs(&[&ambiguous.id])
            .unwrap(),
        guarded,
        "an unattempted alternate key preserves the existing exact proof"
    );
    assert_eq!(
        source.arm_wire_queue_guard(&competing, true).unwrap(),
        WireQueueGuardArm::Armed
    );
    assert!(
        source
            .wire_unattempted_delivery_proofs(&[&ambiguous.id])
            .unwrap()
            .is_empty(),
        "an alternate guard also blocks export before an attempt is observed"
    );
    assert!(
        source
            .clear_wire_queue_guard_after_no_spawn(&competing)
            .unwrap()
    );
    competing =
        competing.with_status_update(DeliveryStatus::Pending, true, At::from_unix_millis(11));
    source
        .import_wire_batch(&[], std::slice::from_ref(&competing))
        .unwrap();
    (ambiguous, guarded, competing)
}

fn competing_attempt_stays_in_the_mailbox(source: &(impl MessageStore + AgentRegistry)) {
    let (ambiguous, guarded, competing) = competing_attempt(source);
    let (fresh, fresh_receipts) = source
        .send_wire_awaiting_daemon(direct_mail("First delivery"))
        .unwrap();
    let filler: Vec<_> = (0..MAX_SYNC_BATCH_ITEMS - 2)
        .map(|index| {
            let mut message = fresh.clone();
            message.id = MessageId(seq_iri(10_000 + index as u64));
            message.thread_id = message.id.clone();
            message
        })
        .collect();
    source.import_wire_batch(&filler, &[]).unwrap();
    let start = PeerJournalPositions::default();
    let journal = PeerSyncJournal::capture(source, start).unwrap();
    let batches = journal.into_batches(start);
    assert!(batches.len() > 1);
    assert!(batches[0].1.messages.contains(&ambiguous));
    assert!(batches[0].1.messages.contains(&fresh));
    assert!(batches[0].1.receipts.is_empty());
    assert_eq!(
        batches[0].1.direct_delivery_proofs.as_deref(),
        Some(fresh_receipts.as_slice())
    );

    let receiver = MemStore::default();
    let mut confirmed = start;
    for (position, batch) in batches {
        position.verify(confirmed, &batch).unwrap();
        receiver
            .import_peer_wire_batch(
                &batch.messages,
                &batch.receipts,
                batch.direct_delivery_proofs.as_deref().unwrap_or_default(),
                At::from_unix_millis(12),
            )
            .unwrap();
        confirmed = position.through;
    }
    let receipts = receiver.list_wire_receipts(&ambiguous.id).unwrap();
    assert!(receipts.contains(&competing));
    assert!(receipts.contains(&guarded[0]));
    assert!(
        receiver
            .wire_peer_inbox_only_messages(&[&ambiguous.id])
            .unwrap()
            .contains(&ambiguous.id)
    );
    let admissions = receiver.list_wire_delivery_admissions().unwrap();
    assert_eq!(admissions.len(), 1);
    assert_eq!(admissions[0].message_id, fresh.id);
}

#[test]
fn competing_attempt_suppresses_split_catchup_proof_on_every_backend() {
    competing_attempt_stays_in_the_mailbox(&MemStore::default());
    let dir = tempfile::tempdir().unwrap();
    competing_attempt_stays_in_the_mailbox(
        &RedbStore::open(&dir.path().join("wire.redb")).unwrap(),
    );
    competing_attempt_stays_in_the_mailbox(&FerroStore::open(dir.path().join("wire.fls")).unwrap());
}

#[test]
fn competing_attempt_suppresses_proof_in_a_remote_store_read() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s.sock");
    let _server = FerroStoreServer::bind_unix(&socket, FerroStore::in_memory()).unwrap();
    let source = FerroStore::connect_uri(&format!("unix://{}", socket.display())).unwrap();
    let (ambiguous, _, _) = competing_attempt(&source);
    let (fresh, fresh_receipts) = source
        .send_wire_awaiting_daemon(direct_mail("First delivery"))
        .unwrap();
    assert_eq!(
        source
            .wire_unattempted_delivery_proofs(&[&ambiguous.id, &fresh.id])
            .unwrap(),
        fresh_receipts
    );
}
