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
