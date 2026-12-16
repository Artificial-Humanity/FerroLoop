use super::*;
use fl_store::{BackendKind, StoreOptions, open_store_with};

fn args() -> SendWireArgs {
    let mut args = mail("alice", "negotiated group");
    args.to = WireAddress::All;
    args.at = now_at();
    args
}

pub(super) fn connect<S: MessageStore + AgentRegistry + Send + Sync + 'static>(
    inner: &Arc<DaemonInner<S>>,
    node: &str,
    journal: u8,
    names: &[&str],
) -> (u64, Receiver<PeerFrame>) {
    let (tx, rx) = mpsc::channel();
    let id = inner.register_peer(
        node.into(),
        tx,
        Some(PeerSyncProgress {
            node_id: node.into(),
            incarnation: PeerJournalIncarnation([journal; 16]),
            confirmed: PeerJournalPositions::default(),
        }),
    );
    lock(&inner.peers).get_mut(&id).unwrap().group_routes =
        Some(names.iter().map(|s| s.to_string()).collect());
    advertise(inner, id);
    (id, rx)
}

pub(super) fn advertise<S: MessageStore + AgentRegistry + Send + Sync + 'static>(
    inner: &DaemonInner<S>,
    id: u64,
) {
    let PeerFrame::GroupRoutes { names } = inner.group_routes_frame() else {
        unreachable!()
    };
    lock(&inner.peers).get_mut(&id).unwrap().advertised = names;
}

fn hold<S>(inner: &DaemonInner<S>, name: &str) {
    lock(&inner.routes).upsert_explicit(
        name,
        VendorRoute::Webhook {
            socket_path: inner.config.socket_path.with_extension(name),
        },
        now_at(),
    );
    lock(&inner.dispatch_queues)
        .entry(name.into())
        .or_default()
        .worker_active = true;
}

fn send(inner: &Arc<DaemonInner<RedbStore>>) -> (WireMessage, Vec<DeliveryReceipt>) {
    let LocalResponse::Sent { message, receipts } = inner
        .handle_local_request(LocalRequest::Send { args: args() })
        .0
    else {
        panic!()
    };
    (message, receipts)
}

fn offer(message: &WireMessage, rows: &[DeliveryReceipt]) -> PeerFrame {
    PeerFrame::GroupOffer {
        message: message.clone(),
        receipts: rows.to_vec(),
        recipients: rows.iter().map(|r| r.recipient_id.clone()).collect(),
    }
}

#[test]
fn lost_deferred_reservation_cannot_expand_to_late_owners() {
    use fl_core::ferrowire::WireHubDelivery;

    for backend in [BackendKind::Ferro, BackendKind::Redb] {
        for hub in [false, true] {
            for fault in [Fault::Error, Fault::Missing] {
                let tmp = TempDir::new().unwrap();
                let open = || {
                    let store = open_store_with(
                        &tmp.path().join("origin"),
                        &StoreOptions {
                            backend: Some(backend),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                    fault_rig_with_store(&tmp, store)
                };
                let inner = open();
                for name in ["alice", "bob"] {
                    inner.store.register_agent(group_member(name)).unwrap();
                }
                let (message, mut rows) = if hub {
                    inner
                        .store
                        .inner
                        .send_wire_from_hub(args(), &WireHubDelivery::Group(BTreeSet::new()))
                } else {
                    inner.store.send_wire_awaiting_daemon(args())
                }
                .unwrap();
                rows.sort_by(|a, b| a.recipient_id.cmp(&b.recipient_id));
                let (_, first) = connect(&inner, "first", 1, &["alice"]);
                *lock(&inner.store.next_group_reservation) = fault;
                let result = inner.drain_awaiting_daemon_messages_inner(true);
                if hub {
                    result.unwrap();
                    assert_eq!(
                        inner.store.list_wire_publications().unwrap(),
                        std::slice::from_ref(&message.id)
                    );
                } else {
                    result.unwrap_err();
                }
                assert!(matches!(
                    *lock(&inner.store.next_group_reservation),
                    Fault::Forward
                ));
                assert!(first.try_recv().is_err());
                drop(inner);

                // Neither a replacement for Alice nor a newly routed Bob was selected.
                let inner = open();
                let (_, late) = connect(&inner, "late", 2, &["alice"]);
                hold(&inner, "bob");
                inner.drain_awaiting_daemon_messages_inner(true).unwrap();
                assert_eq!(
                    late.try_recv().unwrap(),
                    PeerFrame::Publish {
                        group_offer: false,
                        message: message.clone(),
                        receipts: rows.clone(),
                        direct_delivery_proof: None,
                    }
                );
                assert!(late.try_recv().is_err());
                assert!(lock(&inner.dispatch_queues)["bob"].pending.is_empty());
                assert_eq!(inner.store.list_wire_receipts(&message.id).unwrap(), rows);
                assert!(inner.store.list_wire_publications().unwrap().is_empty());
                assert!(
                    inner
                        .store
                        .list_wire_delivery_admissions()
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }
}

#[test]
fn interrupted_send_never_selects_a_new_owner_after_restart() {
    for backend in [BackendKind::Ferro, BackendKind::Redb] {
        for selected in [false, true] {
            let tmp = TempDir::new().unwrap();
            let open = || {
                let store = open_store_with(
                    &tmp.path().join("origin"),
                    &StoreOptions {
                        backend: Some(backend),
                        ..Default::default()
                    },
                )
                .unwrap();
                rig_inner(
                    &tmp,
                    Arc::new(store),
                    hosted_reference::<AnyStore>,
                    |_, _, _| {},
                )
            };
            let inner = open();
            inner.store.register_agent(group_member("alice")).unwrap();
            let (_, _link) = connect(&inner, "first", 1, if selected { &["alice"] } else { &[] });
            // Stop at the first instruction after the Store accepts the envelope.
            *lock(&inner.after_wire_accept) = Some(Box::new(|| panic!("interrupted")));
            let mut send = args();
            let id = MessageId(fl_core::ids::seq_iri(1234));
            send.id = Some(id.clone());
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    inner.handle_local_request(LocalRequest::Send { args: send })
                }))
                .is_err()
            );
            drop(inner);

            let inner = open();
            let (_, late) = connect(&inner, "late", 2, &["alice"]);
            inner.drain_awaiting_daemon_messages_inner(true).unwrap();
            let message = inner.store.get_wire_message(&id).unwrap().unwrap();
            let rows = inner.store.list_wire_receipts(&id).unwrap();
            assert!(
                late.try_iter()
                    .all(|frame| matches!(frame, PeerFrame::Publish { .. }))
            );
            let (_, first) = connect(&inner, "first", 1, &["alice"]);
            inner.drain_awaiting_daemon_messages_inner(true).unwrap();
            assert_eq!(
                first.try_recv().ok(),
                selected.then(|| offer(&message, &rows))
            );
            if !selected {
                // Even an exact offer cannot turn the origin's empty selection into a claim.
                hold(&inner, "alice");
                let (peer, reply) = connect(&inner, "return", 3, &[]);
                inner
                    .process_incoming_peer_frame(peer, offer(&message, &rows))
                    .unwrap();
                assert!(reply.try_recv().is_err());
                assert!(
                    inner
                        .store
                        .list_wire_delivery_admissions()
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }
}

#[test]
fn missed_withdrawal_recovers_on_the_same_link_without_a_new_advertisement() {
    let origin = rig();
    let dest = rig();
    let inner = &origin.inner;
    lock(&inner.peers).clear();
    inner.store.register_agent(group_member("alice")).unwrap();
    let (peer, frames) = connect(inner, "dest", 1, &["alice"]);
    hold(&dest.inner, "alice");
    let (source, replies) = connect(&dest.inner, "origin", 2, &[]);
    let (message, rows) = send(inner);
    lock(&dest.inner.routes).entries.remove("alice");
    dest.inner
        .process_incoming_peer_frame(source, frames.try_recv().unwrap())
        .unwrap();
    assert!(replies.try_recv().is_err());
    hold(&dest.inner, "alice");
    let (_, other) = connect(inner, "other", 3, &["alice"]);
    let deadline = Instant::now() + Duration::from_secs(3);
    let replay = loop {
        inner.drain_awaiting_daemon_messages_inner(false).unwrap();
        if let Ok(frame) = frames.try_recv() {
            break frame;
        }
        assert!(
            Instant::now() < deadline,
            "no replay after transient withdrawal"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(replay, offer(&message, &rows));
    dest.inner
        .process_incoming_peer_frame(source, replay)
        .unwrap();
    inner
        .process_incoming_peer_frame(peer, replies.try_recv().unwrap())
        .unwrap();
    inner.drain_awaiting_daemon_messages_inner(false).unwrap();
    assert!(
        inner
            .store
            .list_wire_delivery_admissions()
            .unwrap()
            .is_empty()
    );
    assert!(frames.try_recv().is_err() && other.try_recv().is_err());
    assert_eq!(lock(&dest.inner.dispatch_queues)["alice"].pending.len(), 1);
}

#[test]
fn unanswered_replays_are_bounded_and_stay_on_the_original_link() {
    let origin = rig();
    let inner = &origin.inner;
    lock(&inner.peers).clear();
    inner.store.register_agent(group_member("alice")).unwrap();
    let (peer, frames) = connect(inner, "dest", 1, &["alice"]);
    let (_, parallel) = connect(inner, "dest", 1, &["alice"]);
    let (message, rows) = send(inner);
    let expected = offer(&message, &rows);
    assert_eq!(frames.try_recv().unwrap(), expected);
    for attempt in 0..=GROUP_OFFER_RETRIES {
        // Move only the timer. Leave the negotiated link and pin intact.
        lock(&inner.peers)
            .get_mut(&peer)
            .unwrap()
            .in_flight_groups
            .get_mut(&message.id)
            .unwrap()
            .retry_at = Instant::now();
        inner.drain_awaiting_daemon_messages_inner(false).unwrap();
        assert_eq!(
            frames.try_recv().ok(),
            (attempt < GROUP_OFFER_RETRIES).then(|| expected.clone())
        );
        assert!(parallel.try_recv().is_err());
    }
    assert_eq!(
        inner.store.list_wire_delivery_admissions().unwrap().len(),
        1
    );
    inner
        .process_incoming_peer_frame(
            peer,
            PeerFrame::GroupAccepted {
                message_id: message.id,
            },
        )
        .unwrap();
    assert!(
        inner
            .store
            .list_wire_delivery_admissions()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn lost_acceptance_after_zero_key_hold_confirms_only_the_original_offer() {
    let dest = rig();
    let inner = &dest.inner;
    dest.source.register_agent(group_member("alice")).unwrap();
    let _listener =
        crate::test_isolation::bind_unix_fixture(inner.config.socket_path.with_extension("alice"))
            .unwrap();
    hold(inner, "alice");
    let (peer, replies) = connect(inner, "origin", 1, &[]);
    let mut send = args();
    send.at = At::from_unix_millis(now_at().unix_millis() - 1000);
    let (message, rows) = dest.source.send_wire(send).unwrap();
    inner
        .process_incoming_peer_frame(peer, offer(&message, &rows))
        .unwrap();
    assert!(matches!(
        replies.try_recv(),
        Ok(PeerFrame::GroupAccepted { .. })
    ));
    inner.unregister_peer(peer);
    with_transport(
        Err("composer_occupied_by_non_wire_input: holding delivery without sending keys".into()),
        || {
            Arc::clone(inner).run_recipient_queue("alice".into());
            assert_eq!(TRANSPORT_CALLS.with(Cell::get), 1);
        },
    );
    let current = inner.store.list_wire_receipts(&message.id).unwrap();
    assert!(current[0].is_unattempted() && current[0].updated_at > rows[0].updated_at);
    assert!(
        inner.store.list_wire_delivery_admissions().unwrap()[0]
            .group
            .as_ref()
            .unwrap()
            .matches(&current[0])
    );
    hold(inner, "alice");
    let (peer, replies) = connect(inner, "origin", 1, &[]);
    let mut wrong = rows.clone();
    wrong[0].updated_at = At::from_unix_millis(1);
    inner
        .process_incoming_peer_frame(peer, offer(&message, &wrong))
        .unwrap();
    assert!(replies.try_recv().is_err());
    inner
        .process_incoming_peer_frame(peer, offer(&message, &rows))
        .unwrap();
    assert!(
        matches!(replies.try_recv(), Ok(PeerFrame::GroupAccepted { message_id }) if message_id == message.id)
    );
    assert_eq!(
        inner.store.list_wire_receipts(&message.id).unwrap(),
        current
    );
    assert!(lock(&inner.dispatch_queues)["alice"].pending.is_empty());
}

#[test]
fn parallel_group_import_precedes_positioned_receipts() {
    for path in ["publish", "offer", "sync"] {
        let relay = rig();
        relay.source.register_agent(group_member("alice")).unwrap();
        let (message, rows) = relay.source.send_wire(args()).unwrap();
        let inner = &relay.inner;
        lock(&inner.peers).clear();
        hold(inner, "alice");
        let (source, echo) = connect(inner, "source", 1, &[]);
        let (parallel, replies) = connect(inner, "source", 1, &[]);
        let (_, outgoing) = connect(inner, "dest", 2, &["alice"]);
        let (_, duplicate) = connect(inner, "dest", 2, &["alice"]);
        let deliver = |link, frame| inner.process_incoming_peer_frame(link, frame).unwrap();
        deliver(
            source,
            PeerFrame::PositionedSyncBatch {
                position: PeerSyncPosition {
                    after: (0, 0, 0).into(),
                    through: (1, 0, 0).into(),
                    receipt_message_through: 1,
                },
                batch: PeerSyncBatch {
                    messages: vec![message.clone()],
                    ..Default::default()
                },
            },
        );
        assert!(
            matches!(outgoing.try_recv(), Ok(PeerFrame::Publish { receipts, .. }) if receipts.is_empty())
        );
        let live = match path {
            "publish" => PeerFrame::Publish {
                group_offer: false,
                message: message.clone(),
                receipts: rows.clone(),
                direct_delivery_proof: None,
            },
            "offer" => offer(&message, &rows),
            _ => PeerFrame::SyncBatch {
                registry_events: vec![],
                messages: vec![message.clone()],
                receipts: rows.clone(),
                direct_delivery_proofs: None,
            },
        };
        deliver(parallel, live.clone());
        assert_eq!(
            outgoing.try_recv().ok(),
            Some(PeerFrame::ReceiptUpdate {
                receipt: rows[0].clone(),
            }),
            "{path}"
        );
        deliver(parallel, live);
        deliver(
            source,
            PeerFrame::PositionedSyncBatch {
                position: PeerSyncPosition {
                    after: (1, 0, 0).into(),
                    through: (1, 1, 0).into(),
                    receipt_message_through: 1,
                },
                batch: PeerSyncBatch {
                    receipts: rows,
                    ..Default::default()
                },
            },
        );
        assert!(echo.try_recv().is_err());
        assert!(
            replies
                .try_iter()
                .all(|f| matches!(f, PeerFrame::GroupAccepted { .. }))
        );
        assert!(outgoing.try_recv().is_err() && duplicate.try_recv().is_err());
        assert_eq!(
            lock(&inner.dispatch_queues)["alice"].pending.len(),
            usize::from(path == "offer")
        );
    }
}

#[test]
fn split_positioned_group_changes_reach_connected_mailboxes_once() {
    let relay = rig();
    let dest = rig();
    relay.source.register_agent(group_member("alice")).unwrap();
    let (message, rows) = relay.source.send_wire(args()).unwrap();
    for inner in [&relay.inner, &dest.inner] {
        hold(inner, "alice");
    }
    lock(&relay.inner.peers).clear();
    let (source, echo) = connect(&relay.inner, "origin", 1, &[]);
    let (overlap, other_echo) = connect(&relay.inner, "origin", 1, &[]);
    let (_, outgoing) = connect(&relay.inner, "dest", 2, &["alice"]);
    let (_, duplicate) = connect(&relay.inner, "dest", 2, &["alice"]);
    let forward = |after: (u64, u64, u64), through: (u64, u64, u64), batch: PeerSyncBatch| {
        let frame = PeerFrame::PositionedSyncBatch {
            position: PeerSyncPosition {
                after: after.into(),
                through: through.into(),
                receipt_message_through: through.0,
            },
            batch,
        };
        for link in [source, overlap] {
            relay
                .inner
                .process_incoming_peer_frame(link, frame.clone())
                .unwrap();
        }
        assert!(echo.try_recv().is_err() && other_echo.try_recv().is_err());
        let frames: Vec<_> = outgoing.try_iter().chain(duplicate.try_iter()).collect();
        for frame in &frames {
            dest.inner
                .process_incoming_peer_frame(dest.sender, frame.clone())
                .unwrap();
        }
        frames
    };
    let first = forward(
        (0, 0, 0),
        (1, 0, 0),
        PeerSyncBatch {
            messages: vec![message.clone()],
            ..Default::default()
        },
    );
    assert!(
        matches!(first.as_slice(), [PeerFrame::Publish { receipts, group_offer: false, .. }] if receipts.is_empty())
    );
    let second = forward(
        (1, 0, 0),
        (1, 1, 0),
        PeerSyncBatch {
            receipts: rows.clone(),
            ..Default::default()
        },
    );
    assert_eq!(
        second,
        [PeerFrame::ReceiptUpdate {
            receipt: rows[0].clone()
        }]
    );
    assert_eq!(
        dest.inner.store.list_wire_receipts(&message.id).unwrap(),
        rows
    );
    let delivered = rows[0].with_status_update(DeliveryStatus::Delivered, true, now_at());
    let ack = delivered.with_status_update(DeliveryStatus::Acked, false, now_at());
    let changes = forward(
        (1, 1, 0),
        (1, 3, 0),
        PeerSyncBatch {
            receipts: vec![delivered, ack.clone()],
            ..Default::default()
        },
    );
    assert_eq!(
        changes,
        [PeerFrame::ReceiptUpdate {
            receipt: ack.clone()
        }]
    );
    assert_eq!(
        dest.inner.store.list_wire_receipts(&message.id).unwrap(),
        [ack]
    );
    let (next, rows) = relay.source.send_wire(args()).unwrap();
    let together = forward(
        (1, 3, 0),
        (2, 4, 0),
        PeerSyncBatch {
            messages: vec![next],
            receipts: rows.clone(),
            ..Default::default()
        },
    );
    assert!(
        matches!(together.as_slice(), [PeerFrame::Publish { receipts, group_offer: false, .. }] if receipts == &rows)
    );
    // A rejection belongs to the conflicting copy. Both positioned links
    // advance, but only the link that committed the group can relay it.
    let (valid, rows) = relay.source.send_wire(args()).unwrap();
    let mut conflict = valid.clone();
    conflict.body.push_str(" conflicting copy");
    let frames = forward(
        (2, 4, 0),
        (4, 5, 0),
        PeerSyncBatch {
            messages: vec![valid.clone(), conflict],
            receipts: rows.clone(),
            ..Default::default()
        },
    );
    assert_eq!(
        frames,
        [PeerFrame::Publish {
            group_offer: false,
            message: valid.clone(),
            receipts: rows.clone(),
            direct_delivery_proof: None,
        }]
    );
    for link in [source, overlap] {
        let peers = lock(&relay.inner.peers);
        assert_eq!(
            peers[&link].sync.as_ref().unwrap().confirmed,
            (4, 5, 0).into()
        );
    }
    for inner in [&relay.inner, &dest.inner] {
        assert_eq!(
            inner.store.get_wire_message(&valid.id).unwrap().as_ref(),
            Some(&valid)
        );
        assert_eq!(inner.store.list_wire_receipts(&valid.id).unwrap(), rows);
        assert!(
            inner
                .store
                .list_wire_delivery_admissions()
                .unwrap()
                .is_empty()
        );
        assert!(lock(&inner.dispatch_queues)["alice"].pending.is_empty());
    }
}

#[test]
fn registration_replacement_before_group_claim_leaves_the_reservation_available() {
    let node = group_rig();
    let inner = &node.inner;
    inner.store.register_agent(group_member("alice")).unwrap();
    hold(inner, "alice");
    let (message, rows) = send(inner);
    let path = inner.config.routes_path.clone();
    let replacement = VendorRoute::Webhook {
        socket_path: node._tmp.path().join("replacement.sock"),
    };
    *lock(&inner.before_direct_route_admission) = Some(Box::new(move || {
        let mut routes = RouteTable::default();
        routes.upsert_explicit("alice", replacement, now_at());
        routes.save(path.as_deref()).unwrap();
    }));
    let mut report = DispatchReport {
        required_receipt_id: Some(rows[0].recipient_id.clone()),
        ..Default::default()
    };
    assert_no_ordinary_transport(|| {
        inner
            .dispatch_and_refresh_route(
                &message,
                "alice",
                now_at(),
                &DirectDispatchAttempt::new(DirectDispatch::Existing),
                &mut report,
            )
            .unwrap();
    });
    assert!(lock(&inner.before_direct_route_admission).is_none());
    assert_eq!(inner.store.list_wire_receipts(&message.id).unwrap(), rows);
    assert!(
        inner.store.list_wire_delivery_admissions().unwrap()[0]
            .group
            .as_ref()
            .unwrap()
            .matches(&rows[0])
    );
}

#[test]
fn runtime_replacement_during_group_claim_prevents_transport() {
    for backend in [BackendKind::Ferro, BackendKind::Redb] {
        let tmp = TempDir::new().unwrap();
        let store = open_store_with(
            &tmp.path().join("local"),
            &StoreOptions {
                backend: Some(backend),
                ..Default::default()
            },
        )
        .unwrap();
        let mut inner = fault_rig_with_store(&tmp, store);
        Arc::get_mut(&mut inner)
            .unwrap()
            .hosted_codex_delivery_lookup =
            |store, name| hosted_codex_delivery_binding(&store.inner, name);
        inner.store.register_agent(group_member("alice")).unwrap();
        hold(&inner, "alice");
        let LocalResponse::Sent { message, receipts } = inner
            .handle_local_request(LocalRequest::Send { args: args() })
            .0
        else {
            panic!()
        };
        let store = Arc::clone(&inner.store);
        *lock(&inner.store.at_delivery_claim) = Some(Box::new(move || {
            set_hosted_codex_assistant(&store.inner, "alice", "gen-2", Some("replacement"));
        }));
        let mut report = DispatchReport {
            required_receipt_id: Some(receipts[0].recipient_id.clone()),
            ..Default::default()
        };
        assert_no_ordinary_transport(|| {
            inner
                .dispatch_and_refresh_route(
                    &message,
                    "alice",
                    now_at(),
                    &DirectDispatchAttempt::new(DirectDispatch::Existing),
                    &mut report,
                )
                .unwrap();
        });
        assert!(lock(&inner.store.at_delivery_claim).is_none());
        assert_eq!(
            inner.store.list_wire_receipts(&message.id).unwrap(),
            receipts
        );
        assert!(
            inner.store.list_wire_delivery_admissions().unwrap()[0]
                .group
                .as_ref()
                .unwrap()
                .matches(&receipts[0])
        );
    }
}

#[test]
fn group_retry_requires_the_consumed_claim_and_original_runtime() {
    for backend in [BackendKind::Ferro, BackendKind::Redb] {
        let tmp = TempDir::new().unwrap();
        let store = open_store_with(
            &tmp.path().join("retry"),
            &StoreOptions {
                backend: Some(backend),
                ..Default::default()
            },
        )
        .unwrap();
        let inner = fault_rig_with_store(&tmp, store);
        inner.store.register_agent(group_member("alice")).unwrap();
        hold(&inner, "alice");
        let LocalResponse::Sent { message, receipts } = inner
            .handle_local_request(LocalRequest::Send { args: args() })
            .0
        else {
            panic!()
        };
        let store = &inner.store.inner;
        let (_, Some(runtime)) = hosted_codex_delivery_binding(store, "alice").unwrap() else {
            panic!()
        };
        let claim = WireGroupChange::Claim(&receipts[0], Some(&runtime));
        let retry = WireGroupChange::RecheckClaim(&receipts[0], &runtime);
        let change = |op| store.change_wire_group_admission(&message.id, op).unwrap();
        assert!(!change(retry));
        assert!(change(claim));
        assert!(change(retry));
        assert!(!change(claim));
        // The runtime changes after the worker's lookup but before the Store check.
        set_hosted_codex_assistant(store, "alice", "gen-2", Some("replacement"));
        assert!(!change(retry));
        assert_eq!(store.list_wire_receipts(&message.id).unwrap(), receipts);
    }
}

#[test]
fn separate_journals_cannot_share_an_owner_or_unpin_a_retry() {
    let rig = rig();
    let inner = &rig.inner;
    lock(&inner.peers).clear();
    inner.store.register_agent(group_member("alice")).unwrap();
    let (first, frames) = connect(inner, "dest", 1, &["alice"]);
    let (message, _) = send(inner);
    assert!(matches!(
        frames.try_recv(),
        Ok(PeerFrame::GroupOffer { .. })
    ));
    inner.unregister_peer(first);

    let (a, old) = connect(inner, "dest", 1, &["alice"]);
    let (_, new) = connect(inner, "dest", 2, &["alice"]);
    inner.drain_awaiting_daemon_messages_inner(true).unwrap();
    assert!(
        old.try_recv().is_err() && new.try_recv().is_err(),
        "ambiguous retry"
    );
    let (history, _) = send(inner);
    for link in [&old, &new] {
        assert!(
            matches!(link.try_recv(), Ok(PeerFrame::Publish {message, ..}) if message == history)
        );
    }
    inner.unregister_peer(a);
    inner.drain_awaiting_daemon_messages_inner(true).unwrap();
    assert!(matches!(new.try_recv(), Ok(PeerFrame::GroupOffer {message:m,..}) if m == message));
    assert!(new.try_recv().is_err());
    let admissions = inner.store.list_wire_delivery_admissions().unwrap();
    assert_eq!(admissions.len(), 1);
    assert_eq!(admissions[0].message_id, message.id);
}

#[test]
fn withdrawal_retries_the_same_pin_only_when_its_routes_return() {
    let origin = rig();
    let inner = &origin.inner;
    lock(&inner.peers).clear();
    inner.store.register_agent(group_member("alice")).unwrap();
    let (peer, rx) = connect(inner, "dest", 1, &["alice"]);
    let (message, rows) = send(inner);
    assert_eq!(rx.try_recv().unwrap(), offer(&message, &rows));
    let (_, other) = connect(inner, "other", 2, &["alice"]);
    let advertise = |routes: &[&str]| {
        inner
            .process_incoming_peer_frame(
                peer,
                PeerFrame::GroupRoutes {
                    names: routes.iter().map(|name| name.to_string()).collect(),
                },
            )
            .unwrap();
        inner.drain_awaiting_daemon_messages_inner(true).unwrap();
        assert!(other.try_recv().is_err());
    };
    advertise(&["alice", "other"]);
    assert!(
        rx.try_recv().is_err(),
        "an unrelated name must not duplicate an offer"
    );
    advertise(&[]);
    assert!(rx.try_recv().is_err());
    advertise(&["alice"]);
    assert_eq!(rx.try_recv().unwrap(), offer(&message, &rows));
}

#[test]
fn late_routes_never_promote_history_or_a_legacy_publish_marker() {
    for missing in [true, false] {
        let origin = rig();
        let inner = &origin.inner;
        lock(&inner.peers).clear();
        inner.store.register_agent(group_member("alice")).unwrap();
        let (peer, rx) = connect(inner, "dest", 1, &[]);
        if missing {
            lock(&inner.peers).get_mut(&peer).unwrap().group_routes = None;
        }
        let (message, receipts) = send(inner);
        assert!(matches!(
            rx.try_recv(),
            Ok(PeerFrame::Publish {
                group_offer: false,
                ..
            })
        ));
        inner.unregister_peer(peer);
        let (_, fresh) = connect(inner, "dest", 2, &["alice"]);
        inner.drain_awaiting_daemon_messages_inner(true).unwrap();
        assert!(fresh.try_recv().is_err());
        assert!(
            inner
                .store
                .list_wire_delivery_admissions()
                .unwrap()
                .is_empty()
        );
        let dest = rig();
        hold(&dest.inner, "alice");
        dest.inner
            .process_incoming_peer_frame(
                dest.sender,
                PeerFrame::Publish {
                    group_offer: true,
                    message: message.clone(),
                    receipts: receipts.clone(),
                    direct_delivery_proof: None,
                },
            )
            .unwrap();
        assert_eq!(
            dest.inner.store.list_wire_receipts(&message.id).unwrap(),
            receipts
        );
        assert!(
            dest.inner
                .store
                .list_wire_delivery_admissions()
                .unwrap()
                .is_empty()
        );
        assert!(
            lock(&dest.inner.dispatch_queues)["alice"]
                .pending
                .is_empty()
        );
    }
}

#[test]
fn exact_history_can_reserve_once_but_pending_mismatch_survives_replay() {
    for backend in [BackendKind::Ferro, BackendKind::Redb] {
        let temp = TempDir::new().unwrap();
        let store = Arc::new(
            open_store_with(
                &temp.path().join("receiver"),
                &StoreOptions {
                    backend: Some(backend),
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let dest = rig_inner(&temp, store, hosted_reference::<AnyStore>, |_, _, _| {});
        hold(&dest, "alice");
        let (peer, rx) = connect(&dest, "origin", 1, &[]);
        let origin = rig();
        origin.source.register_agent(group_member("alice")).unwrap();
        for exact in [false, true] {
            let (message, rows) = origin.source.send_wire(args()).unwrap();
            let mut saved = rows.clone();
            if !exact {
                saved[0].updated_at = At::from_unix_millis(1);
            }
            dest.store
                .import_peer_wire_batch(std::slice::from_ref(&message), &saved, &[], now_at())
                .unwrap();
            for _ in 0..2 {
                dest.process_incoming_peer_frame(peer, offer(&message, &rows))
                    .unwrap();
                assert_eq!(dest.store.list_wire_receipts(&message.id).unwrap(), saved);
                assert_eq!(
                    matches!(rx.try_recv(), Ok(PeerFrame::GroupAccepted { .. })),
                    exact
                );
                assert_eq!(
                    dest.store.list_wire_delivery_admissions().unwrap().len(),
                    usize::from(exact)
                );
                dest.store
                    .import_peer_wire_batch(&[], &rows, &[], now_at())
                    .unwrap();
            }
            assert_eq!(
                lock(&dest.dispatch_queues)["alice"].pending.len(),
                usize::from(exact)
            );
        }
    }
}

#[test]
fn reconnect_after_uncertain_write_keeps_the_full_pin_but_needs_only_the_unattempted_route() {
    let origin = rig();
    let inner = &origin.inner;
    lock(&inner.peers).clear();
    for name in ["alice", "bob"] {
        inner.store.register_agent(group_member(name)).unwrap();
    }
    let (peer, frames) = connect(inner, "dest", 1, &["alice", "bob"]);
    let (message, receipts) = send(inner);
    assert_eq!(frames.try_recv().unwrap(), offer(&message, &receipts));
    inner.unregister_peer(peer);

    let alice = receipts
        .iter()
        .find(|r| r.recipient_name == "alice")
        .unwrap();
    let uncertain = alice.with_status_update(DeliveryStatus::Pending, true, now_at());
    inner.store.import_wire_batch(&[], &[uncertain]).unwrap();
    let (peer, frames) = connect(inner, "dest", 1, &[]);
    inner.drain_awaiting_daemon_messages_inner(true).unwrap();
    assert!(frames.try_recv().is_err(), "Bob still needs a route");
    inner
        .process_incoming_peer_frame(
            peer,
            PeerFrame::GroupRoutes {
                names: BTreeSet::from(["bob".into()]),
            },
        )
        .unwrap();

    // A withdrawn route does not excuse a missing or renamed receipt.
    let admissions = inner.store.list_wire_delivery_admissions().unwrap();
    let pin = admissions[0].group.as_ref().unwrap();
    let rows = inner.store.list_wire_receipts(&message.id).unwrap();
    let mut invalid = rows.clone();
    let index = invalid
        .iter()
        .position(|r| r.recipient_name == "alice")
        .unwrap();
    invalid[index].recipient_name = "renamed".into();
    inner.relay_group(&message, &invalid, None, Some(pin), false);
    invalid.remove(index);
    inner.relay_group(&message, &invalid, None, Some(pin), false);
    assert!(frames.try_recv().is_err());

    inner.drain_awaiting_daemon_messages_inner(true).unwrap();
    assert_eq!(frames.try_recv().unwrap(), offer(&message, &rows));
    assert_eq!(
        lock(&inner.peers)[&peer].in_flight_groups[&message.id].required_routes,
        BTreeSet::from(["bob".into()])
    );
}

#[test]
fn replay_after_one_ack_needs_only_the_pending_route() {
    let origin = rig();
    let inner = &origin.inner;
    lock(&inner.peers).clear();
    for name in ["alice", "bob"] {
        inner.store.register_agent(group_member(name)).unwrap();
    }
    let (peer, frames) = connect(inner, "dest", 1, &["alice", "bob"]);
    let (message, receipts) = send(inner);
    assert!(matches!(
        frames.try_recv(),
        Ok(PeerFrame::GroupOffer { .. })
    ));
    inner.unregister_peer(peer);
    let alice = receipts
        .iter()
        .find(|r| r.recipient_name == "alice")
        .unwrap();
    let ack = alice.with_status_update(DeliveryStatus::Acked, false, now_at());
    inner.store.import_wire_batch(&[], &[ack]).unwrap();
    let (peer, frames) = connect(inner, "dest", 2, &["bob"]);
    inner.drain_awaiting_daemon_messages_inner(true).unwrap();
    let PeerFrame::GroupOffer {
        recipients,
        receipts,
        ..
    } = frames.try_recv().unwrap()
    else {
        panic!()
    };
    let bob = receipts.iter().find(|r| r.recipient_name == "bob").unwrap();
    assert!(recipients.contains(&bob.recipient_id));
    inner
        .process_incoming_peer_frame(
            peer,
            PeerFrame::GroupAccepted {
                message_id: message.id,
            },
        )
        .unwrap();
    assert!(
        inner
            .store
            .list_wire_delivery_admissions()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn negotiated_withdrawal_defers_the_whole_subset_until_resolved_or_reserved() {
    let dest = rig();
    let inner = &dest.inner;
    lock(&inner.peers).clear();
    for name in ["alice", "bob"] {
        dest.source.register_agent(group_member(name)).unwrap();
        hold(inner, name);
    }
    let (message, rows) = dest.source.send_wire(args()).unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let _fixture = crate::test_isolation::register_tcp_listener(&socket).unwrap();
    let address = socket.local_addr().unwrap();
    let timeout = Duration::from_secs(5);
    std::thread::scope(|scope| {
        let daemon = scope.spawn(|| {
            let (stream, _) = socket.accept().unwrap();
            inner.handle_peer_connection(WsStream::accept(stream, timeout).unwrap())
        });
        let mut ws = WsStream::connect(&format!("ws://{address}/wire"), timeout).unwrap();
        let (_, sync, groups) = negotiate_peer_sync(
            &mut ws,
            "origin",
            "source",
            &inner.config.psk,
            FIXTURE_JOURNAL,
            true,
            |_, _| (0, 0, 0),
        )
        .unwrap();
        assert!(sync.is_some() && groups);
        ws.set_read_timeout(Some(timeout)).unwrap();
        ws.send_json(&PeerFrame::GroupRoutes {
            names: BTreeSet::new(),
        })
        .unwrap();
        assert_eq!(
            ws.recv_json::<PeerFrame>().unwrap(),
            inner.group_routes_frame()
        );
        assert!(matches!(
            ws.recv_json::<PeerFrame>().unwrap(),
            PeerFrame::PositionedSyncBatch { .. }
        ));

        // The origin selected both members before it saw Alice's withdrawal.
        lock(&inner.routes).entries.remove("alice");
        ws.send_json(&offer(&message, &rows)).unwrap();
        // A subsequent advertisement establishes that the offer was processed.
        let barrier = BTreeSet::from(["barrier".to_string()]);
        ws.send_json(&PeerFrame::GroupRoutes {
            names: barrier.clone(),
        })
        .unwrap();
        wait_on_recovery(|| {
            lock(&inner.peers)
                .values()
                .any(|peer| peer.group_routes.as_ref() == Some(&barrier))
        });
        assert!(
            inner
                .store
                .list_wire_delivery_admissions()
                .unwrap()
                .is_empty()
        );
        assert!(lock(&inner.dispatch_queues)["bob"].pending.is_empty());
        assert_eq!(inner.store.list_wire_receipts(&message.id).unwrap(), rows);

        let alice = rows.iter().find(|r| r.recipient_name == "alice").unwrap();
        let ack = alice.with_status_update(DeliveryStatus::Acked, false, now_at());
        ws.send_json(&PeerFrame::ReceiptUpdate { receipt: ack })
            .unwrap();
        ws.send_json(&offer(&message, &rows)).unwrap();
        loop {
            match ws.recv_json::<PeerFrame>().unwrap() {
                PeerFrame::GroupRoutes { .. } => continue,
                PeerFrame::GroupAccepted { message_id } if message_id == message.id => break,
                frame => panic!("unexpected response {frame:?}"),
            }
        }
        let admissions = inner.store.list_wire_delivery_admissions().unwrap();
        assert_eq!(admissions.len(), 1);
        let pending = &admissions[0].group.as_ref().unwrap().recipients;
        let bob = rows.iter().find(|r| r.recipient_name == "bob").unwrap();
        assert_eq!(
            pending,
            &BTreeMap::from([(bob.recipient_id.clone(), "bob".into())])
        );
        ws.close().unwrap();
        daemon.join().unwrap().unwrap();
    });
}

#[test]
fn timed_group_recovery_expires_while_waiting_for_registration() {
    let (_tmp, mut inner) = fault_rig();
    inner.store.register_agent(group_member("alice")).unwrap();
    let listener =
        crate::test_isolation::bind_unix_fixture(inner.config.socket_path.with_extension("alice"))
            .unwrap();
    listener.set_nonblocking(true).unwrap();
    hold(&inner, "alice");
    let entry = lock(&inner.routes).get("alice").unwrap().clone();
    let mut send = args();
    let deadline = send.at.unix_millis() + 1000;
    send.deadline_at = Some(At::from_unix_millis(deadline));
    CLOCK_MS.set(Some(deadline - 1));
    let LocalResponse::Sent { message, receipts } = inner
        .handle_local_request(LocalRequest::Send { args: send })
        .0
    else {
        panic!()
    };
    // Runtime lookup runs under the registration lock. Model a wait which
    // ends exactly at the deadline, with the registration still current.
    let daemon = Arc::get_mut(&mut inner).unwrap();
    daemon.hosted_codex_delivery_lookup = |_, _| {
        CLOCK_MS.set(Some(CLOCK_MS.get().unwrap() + 1));
        Ok((None, None))
    };
    let mut report = DispatchReport {
        required_receipt_id: Some(receipts[0].recipient_id.clone()),
        ..Default::default()
    };
    inner
        .dispatch_and_propagate(
            &message,
            "alice",
            now_at(),
            Some((&entry, RecoveryTarget::FixtureWebhook, None)),
            &DirectDispatchAttempt::new(DirectDispatch::Existing),
            &mut report,
        )
        .unwrap();
    assert_eq!(CLOCK_MS.take(), Some(deadline));
    assert!(listener.accept().is_err());
    assert_eq!(
        inner.store.list_wire_receipts(&message.id).unwrap(),
        receipts
    );
    assert!(
        inner.store.list_wire_delivery_admissions().unwrap()[0]
            .group
            .as_ref()
            .unwrap()
            .matches(&receipts[0])
    );
}

#[test]
fn expired_reservation_cannot_reach_transport() {
    let dest = rig();
    let inner = &dest.inner;
    inner.store.register_agent(group_member("alice")).unwrap();
    hold(inner, "alice");
    let mut send = args();
    send.at = At::from_unix_millis(1);
    send.deadline_at = Some(At::from_unix_millis(2));
    let (msg, rows) = inner.store.send_wire_awaiting_daemon(send).unwrap();
    let old = WireGroupAdmission::pending(&msg, &rows, WireGroupStage::Daemon);
    let local = WireGroupAdmission::pending(&msg, &rows, WireGroupStage::Local);
    assert!(
        inner
            .store
            .change_wire_group_admission(
                &msg.id,
                WireGroupChange::Reserve {
                    expected: Some(&old),
                    local: &local,
                }
            )
            .unwrap()
    );
    let mut report = DispatchReport {
        required_receipt_id: Some(rows[0].recipient_id.clone()),
        ..Default::default()
    };
    with_transport(Ok(()), || {
        inner
            .dispatch_and_refresh_route(
                &msg,
                "alice",
                now_at(),
                &DirectDispatchAttempt::new(DirectDispatch::Existing),
                &mut report,
            )
            .unwrap();
        assert_eq!(TRANSPORT_CALLS.with(Cell::get), 0);
    });
    inner.drain_awaiting_daemon_messages_inner(true).unwrap();
    assert!(
        inner
            .store
            .list_wire_delivery_admissions()
            .unwrap()
            .is_empty()
    );
}
