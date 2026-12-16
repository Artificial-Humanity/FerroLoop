use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use fl_core::{
    agent::{AgentRole, RegisterAgentArgs, RegistryEvent},
    at::At,
    ferrowire::{
        DeliveryReceipt, DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress,
        WireFilter, WireMessage,
    },
    store::{AgentRegistry, MessageStore},
};
use fl_store::RedbStore;
use fl_wire::{
    daemon::{DaemonConfig, DaemonHandle, LocalClient, LocalRequest, LocalResponse, spawn_daemon},
    identity::{RouteTable, VendorRoute},
};

const RECIPIENT: &str = "fixture-recipient";
const SECOND_RECIPIENT: &str = "fixture-mailbox";
const PSK: &[u8] = b"private-loopback-group-fixture-key";
const POLL: Duration = Duration::from_millis(10);

fn now() -> At {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    At::from_unix_millis(millis)
}

fn timeout() -> Duration {
    Duration::from_secs(
        env::var("WIRE_FIXTURE_TIMEOUT_SECS")
            .unwrap()
            .parse()
            .unwrap(),
    )
}

fn quiet_window() -> Duration {
    Duration::from_millis(env::var("WIRE_FIXTURE_QUIET_MS").unwrap().parse().unwrap())
}

fn wait(event: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout();
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {event}");
        thread::sleep(POLL);
    }
}

fn write_atomic(path: &Path, contents: impl AsRef<[u8]>) {
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, contents).unwrap();
    fs::rename(temporary, path).unwrap();
}

fn open_store(work: &Path) -> Arc<RedbStore> {
    fs::create_dir(work).unwrap();
    Arc::new(RedbStore::open(&work.join("store.redb")).unwrap())
}

fn start_daemon(
    store: &Arc<RedbStore>,
    work: &Path,
    node: &str,
    listen_addr: Option<&str>,
    peers: Vec<String>,
) -> DaemonHandle {
    spawn_daemon(
        Arc::clone(store),
        DaemonConfig {
            node_id: node.into(),
            host: node.into(),
            socket_path: work.join("wire.sock"),
            routes_path: Some(work.join("routes.json")),
            home_override: Some(work.into()),
            listen_addr: listen_addr.map(str::to_owned),
            peers,
            psk: PSK.to_vec(),
        },
    )
    .unwrap()
}

fn local_request(daemon: &DaemonHandle, request: &LocalRequest) -> LocalResponse {
    // The local daemon handles one request per connection.
    LocalClient::connect(daemon.socket_path(), timeout())
        .unwrap()
        .request(request)
        .unwrap()
}

fn connected(daemon: &DaemonHandle, expected: &[String]) -> bool {
    #[cfg(integrated)]
    let request = LocalRequest::Status {
        include_codex_queues: false,
    };
    #[cfg(not(integrated))]
    let request = LocalRequest::Status;

    let LocalResponse::Status(status) = local_request(daemon, &request) else {
        panic!("unexpected response to status");
    };
    let mut connected = status.connected_peers;
    connected.sort();
    connected == expected
}

fn seed_registry(store: &RedbStore, shared: &Path, node: &str) {
    let path = shared.join("registry.json");
    if node == "owner0" {
        for name in [RECIPIENT, SECOND_RECIPIENT] {
            store
                .register_agent(RegisterAgentArgs {
                    display_name: name.into(),
                    email: None,
                    project: "group-fixture".into(),
                    role: AgentRole::Assistant,
                    extra_areas: vec![],
                    create_area: true,
                    replace: false,
                    at: now(),
                    by: "fixture".into(),
                })
                .unwrap();
        }
        let events: Vec<_> = store
            .registry_events_after(0)
            .unwrap()
            .into_iter()
            .map(|(_, event)| event)
            .collect();
        write_atomic(&path, serde_json::to_vec(&events).unwrap());
    } else {
        let events: Vec<RegistryEvent> = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        store.import_registry_events(&events).unwrap();
    }
}

fn group() -> SendWireArgs {
    SendWireArgs {
        id: None,
        sender_id: None,
        sender_name: "fixture-sender".into(),
        sender_host: None,
        to: WireAddress::All,
        kind: MessageKind::Mail,
        urgency: MessageUrgency::Normal,
        durable: true,
        subject: "Loopback group handoff".into(),
        body: "Exact original group envelope for the integration fixture.".into(),
        reply_to: None,
        thread_id: None,
        deadline_at: None,
        at: now(),
    }
}

fn sorted(mut receipts: Vec<DeliveryReceipt>) -> Vec<DeliveryReceipt> {
    receipts.sort_by(|left, right| left.recipient_id.cmp(&right.recipient_id));
    receipts
}

fn check_receipts(
    receipts: Vec<DeliveryReceipt>,
    expected: &[DeliveryReceipt],
    handoff: bool,
) -> bool {
    let receipts = sorted(receipts);
    if receipts.len() != expected.len() {
        return false;
    }
    let mut complete = true;
    for (actual, pending) in receipts.iter().zip(expected) {
        assert_eq!(actual.message_id, pending.message_id);
        assert_eq!(actual.recipient_id, pending.recipient_id);
        assert_eq!(actual.recipient_name, pending.recipient_name);
        if handoff && actual.recipient_name == RECIPIENT {
            assert!(
                actual.attempts <= 1,
                "repeated native submission: {actual:?}"
            );
            complete &= actual.status == DeliveryStatus::Acked && actual.attempts == 1;
        } else {
            assert_eq!(actual, pending, "unexpected receipt change");
        }
    }
    complete
}

fn accept_webhook(listener: &UnixListener) -> Option<UnixStream> {
    match listener.accept() {
        Ok((stream, _)) => {
            stream.set_read_timeout(Some(timeout())).unwrap();
            Some(stream)
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => None,
        Err(error) => panic!("webhook accept failed: {error}"),
    }
}

fn take_webhook(listener: &UnixListener) -> Option<WireMessage> {
    let mut line = String::new();
    BufReader::new(accept_webhook(listener)?)
        .read_line(&mut line)
        .unwrap();
    Some(serde_json::from_str(&line).unwrap())
}

fn wait_for_unread_codex(store: &RedbStore, message: &WireMessage) {
    let mut filter = WireFilter {
        recipient: Some(RECIPIENT.into()),
        ..Default::default()
    };
    wait("Codex queue result", || {
        store
            .list_wire_inbox(&filter)
            .unwrap()
            .iter()
            .any(|item| item.receipt.status != DeliveryStatus::Pending)
    });
    filter.unread_only = true;
    let items = store.list_wire_inbox(&filter).unwrap();
    assert_eq!(items.len(), 1, "queue submission must stay unread");
    assert_eq!(&items[0].message, message);
    let receipt = &items[0].receipt;
    assert_eq!(
        (receipt.status, receipt.attempts),
        (DeliveryStatus::Delivered, 1)
    );
    assert!(receipt.acked_at.is_none());
}

fn register_route(daemon: &DaemonHandle, persona: &str, route: VendorRoute) {
    #[cfg(integrated)]
    let register = LocalRequest::register(persona, route, true);
    #[cfg(not(integrated))]
    let register = LocalRequest::RegisterRoute {
        persona: persona.into(),
        route,
    };
    assert!(matches!(
        local_request(daemon, &register),
        LocalResponse::RouteRegistered
    ));
}

fn receive(shared: &Path, node: &str, links: usize, case: &str) {
    let codex = case == "codex";
    let retry = case == "retry";
    let handoff = case == "handoff" || codex || retry;
    let work = shared.join(node);
    let store = open_store(&work);
    seed_registry(&store, shared, node);
    let socket_path = work.join("webhook.sock");
    let listener = |path: &Path| {
        let socket = UnixListener::bind(path).unwrap();
        socket.set_nonblocking(true).unwrap();
        socket
    };
    let webhook = listener(&socket_path);

    let mut daemon = start_daemon(&store, &work, node, Some("127.0.0.1:0"), vec![]);
    let route = if codex {
        VendorRoute::Codex {
            thread_id: "fixture-thread".into(),
            cwd: None,
        }
    } else {
        VendorRoute::Webhook {
            socket_path: socket_path.clone(),
        }
    };
    register_route(&daemon, RECIPIENT, route);
    let initial = if retry {
        // Keep the route advertised, but refuse the initial connection.
        drop(webhook);
        let socket_path = work.join("partial.sock");
        let partial = listener(&socket_path);
        register_route(
            &daemon,
            SECOND_RECIPIENT,
            VendorRoute::Webhook { socket_path },
        );
        partial
    } else {
        webhook
    };

    // The route is registered before any peer can dial. Status includes a link after
    // mutual authentication and the initial route exchange on a negotiated link.
    write_atomic(&work.join("address"), daemon.listen_addr().unwrap());
    wait("authenticated origin links", || {
        connected(&daemon, &vec!["origin@origin".into(); links])
    });
    write_atomic(&work.join("connected"), []);

    let expectation = shared.join("envelope.json");
    wait("origin's committed envelope", || expectation.is_file());
    let (message, mut receipts): (WireMessage, Vec<DeliveryReceipt>) =
        serde_json::from_slice(&fs::read(expectation).unwrap()).unwrap();
    let (webhook, uncertain) = if retry {
        // Close after one byte of a body larger than the socket buffer.
        wait("partial webhook write", || {
            let Some(mut stream) = accept_webhook(&initial) else {
                return false;
            };
            stream.read_exact(&mut [0]).unwrap();
            true
        });
        let observed = shared.join("uncertain.json");
        wait("origin sees uncertain write", || observed.is_file());
        receipts = serde_json::from_slice(&fs::read(observed).unwrap()).unwrap();
        assert_eq!(
            sorted(store.list_wire_receipts(&message.id).unwrap()),
            receipts
        );
        let admissions = store.list_wire_delivery_admissions().unwrap();
        let group = admissions[0].group.as_ref().unwrap();
        for row in &receipts {
            if row.is_unattempted() {
                assert!(group.matches(row));
            } else {
                assert_eq!(
                    group.claimed.get(&row.recipient_id),
                    Some(&row.recipient_name)
                );
            }
        }

        // Reconnect the same owner with only the refused route. Leave the
        // first listener open so a duplicate submission would be visible.
        let address = daemon.listen_addr().unwrap().to_owned();
        drop(daemon);
        let path = work.join("routes.json");
        let mut routes = RouteTable::load(Some(&path));
        assert!(routes.entries.remove(SECOND_RECIPIENT).is_some());
        routes.save(Some(&path)).unwrap();
        fs::remove_file(&socket_path).unwrap();
        let retry_socket = listener(&socket_path);
        daemon = start_daemon(&store, &work, node, Some(&address), vec![]);
        wait("owner reconnect", || {
            connected(&daemon, &["origin@origin".into()])
        });
        (retry_socket, Some(initial))
    } else {
        (initial, None)
    };
    if codex {
        wait_for_unread_codex(&store, &message);
        wait("origin sees unread delivery", || {
            shared.join("unread").is_file()
        });
        let ack = LocalRequest::Ack {
            message_ids: vec![message.id.clone()],
            recipient: RECIPIENT.into(),
        };
        assert!(matches!(
            local_request(&daemon, &ack),
            LocalResponse::Acked { .. }
        ));
    }
    let mut submitted = codex;
    wait("exact group mailbox and webhook outcome", || {
        if let Some(pushed) = take_webhook(&webhook) {
            assert!(handoff, "mailbox history triggered a native submission");
            assert!(!submitted, "group envelope was submitted twice");
            assert_eq!(pushed, message);
            submitted = true;
        }
        let Some(stored) = store.get_wire_message(&message.id).unwrap() else {
            return false;
        };
        assert_eq!(stored, message);
        check_receipts(
            store.list_wire_receipts(&message.id).unwrap(),
            &receipts,
            handoff,
        ) && (submitted == handoff)
    });

    let deadline = Instant::now() + quiet_window();
    loop {
        if let Some(listener) = &uncertain {
            assert!(
                accept_webhook(listener).is_none(),
                "uncertain write repeated"
            );
        }
        assert!(
            take_webhook(&webhook).is_none(),
            "unexpected extra webhook submission"
        );
        assert!(check_receipts(
            store.list_wire_receipts(&message.id).unwrap(),
            &receipts,
            handoff,
        ));
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(POLL);
    }
    if codex {
        assert_eq!(
            fs::read_to_string(shared.join("submissions")).unwrap(),
            "queued\n"
        );
    }
    write_atomic(&work.join("done"), []);
}

#[cfg(not(integrated))]
fn legacy_connect(daemon: &DaemonHandle) -> fl_wire::ws::WsStream {
    use fl_wire::{peer::handshake_peer, ws::WsStream};

    // The public compatibility handshake authenticates v2 while omitting
    // the route-advertisement capability. The daemon should see a live peer.
    let url = format!("ws://{}/wire", daemon.listen_addr().unwrap());
    let mut ws = WsStream::connect(&url, timeout()).unwrap();
    let authentication = handshake_peer(&mut ws, "legacy", "legacy", PSK, 0, 0, 0).unwrap();
    assert_eq!(authentication.remote_node_id, "origin");
    ws.set_read_timeout(Some(timeout())).unwrap();
    ws
}

#[cfg(not(integrated))]
fn legacy_history(
    ws: &mut fl_wire::ws::WsStream,
    message: &WireMessage,
    receipts: &[DeliveryReceipt],
) {
    use fl_wire::ws::WsError;

    let mut saw_publish = false;
    let mut deadline = Instant::now() + timeout();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        ws.set_read_timeout(Some(remaining.max(Duration::from_millis(1))))
            .unwrap();
        let frame: serde_json::Value = match ws.recv_json() {
            Ok(frame) => frame,
            Err(WsError::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(error) => panic!("legacy peer read failed: {error}"),
        };
        match frame["type"].as_str() {
            Some("publish") => {
                assert!(frame.get("group_offer").is_none());
                assert!(frame.get("direct_delivery_proof").is_none());
                assert_eq!(&frame["message"], &serde_json::to_value(message).unwrap());
                let rows: Vec<DeliveryReceipt> =
                    serde_json::from_value(frame["receipts"].clone()).unwrap();
                assert_eq!(sorted(rows), receipts);
                if !saw_publish {
                    saw_publish = true;
                    deadline = Instant::now() + quiet_window();
                }
            }
            Some("sync_batch" | "registry_update" | "receipt_update") => {}
            kind => panic!("unexpected frame on legacy link: {kind:?}"),
        }
    }
    assert!(saw_publish, "legacy peer did not receive history");
}

fn send(shared: &Path, case: &str, links: Vec<usize>) {
    let work = shared.join("origin");
    let store = open_store(&work);
    let mut peers = Vec::new();
    let mut expected_peers = Vec::new();
    let owners: Vec<_> = links
        .iter()
        .enumerate()
        .map(|(index, &count)| {
            let node = format!("owner{index}");
            let owner = shared.join(&node);
            let address = fs::read_to_string(owner.join("address")).unwrap();
            peers.extend(std::iter::repeat_n(format!("ws://{address}/wire"), count));
            expected_peers.extend(std::iter::repeat_n(format!("{node}@{node}"), count));
            owner
        })
        .collect();

    let downgrade = case == "downgrade";
    let daemon = start_daemon(
        &store,
        &work,
        "origin",
        downgrade.then_some("127.0.0.1:0"),
        peers,
    );
    #[cfg(not(integrated))]
    let mut legacy = downgrade.then(|| legacy_connect(&daemon));
    if downgrade {
        expected_peers.push("legacy@legacy".into());
    }
    expected_peers.sort();

    wait("authenticated peers, routes and registry catch-up", || {
        owners.iter().all(|owner| owner.join("connected").is_file())
            && connected(&daemon, &expected_peers)
            && [RECIPIENT, SECOND_RECIPIENT]
                .iter()
                .all(|name| store.agent_by_name(name).unwrap().is_some())
    });

    let mut args = group();
    if case == "retry" {
        args.body = "\u{1}".repeat(256 * 1024);
    }
    let LocalResponse::Sent {
        message,
        receipts: response_receipts,
    } = local_request(&daemon, &LocalRequest::Send { args })
    else {
        panic!("unexpected response to group send");
    };
    assert_eq!(message.to, WireAddress::All);
    // The receiver can report a native attempt before the origin returns Sent.
    // Reconstruct the staged rows independently so mailbox-only rows still have
    // to match the original receipt in both the response and the final store.
    let mut receipts = sorted(
        [RECIPIENT, SECOND_RECIPIENT]
            .into_iter()
            .map(|name| DeliveryReceipt {
                message_id: message.id.clone(),
                recipient_id: store.agent_by_name(name).unwrap().unwrap().id.0,
                recipient_name: name.into(),
                status: DeliveryStatus::Pending,
                attempts: 0,
                updated_at: message.created_at.clone(),
                acked_at: None,
            })
            .collect(),
    );
    let handoff = matches!(case, "handoff" | "codex" | "retry");
    assert_eq!(response_receipts.len(), receipts.len());
    check_receipts(response_receipts, &receipts, handoff);
    write_atomic(
        &shared.join("envelope.json"),
        serde_json::to_vec(&(&message, &receipts)).unwrap(),
    );

    #[cfg(not(integrated))]
    if let Some(peer) = &mut legacy {
        legacy_history(peer, &message, &receipts);
    }
    if case == "codex" {
        wait_for_unread_codex(&store, &message);
        write_atomic(&shared.join("unread"), []);
    }
    if case == "retry" {
        let index = receipts
            .iter()
            .position(|r| r.recipient_name == SECOND_RECIPIENT)
            .unwrap();
        wait("uncertain write and refused connect", || {
            let rows = sorted(store.list_wire_receipts(&message.id).unwrap());
            let row = &rows[index];
            if row.is_unattempted() {
                return false;
            }
            receipts[index] = receipts[index].with_status_update(
                DeliveryStatus::Pending,
                true,
                row.updated_at.clone(),
            );
            assert_eq!(rows, receipts);
            true
        });
        let admissions = store.list_wire_delivery_admissions().unwrap();
        assert_eq!(admissions[0].group.as_ref().unwrap().remote.len(), 2);
        write_atomic(
            &shared.join("uncertain.json"),
            serde_json::to_vec(&receipts).unwrap(),
        );
    }
    wait(
        "recipient observations and origin receipt convergence",
        || {
            check_receipts(
                store.list_wire_receipts(&message.id).unwrap(),
                &receipts,
                handoff,
            ) && owners.iter().all(|owner| owner.join("done").is_file())
                && (case != "retry" || store.list_wire_delivery_admissions().unwrap().is_empty())
        },
    );
}

fn main() {
    let mut arguments = env::args().skip(1);
    let mode = arguments.next().unwrap();
    let shared = PathBuf::from(arguments.next().unwrap());
    match mode.as_str() {
        "receive" => {
            let node = arguments.next().unwrap();
            let links = arguments.next().unwrap().parse().unwrap();
            let case = arguments.next().unwrap();
            receive(&shared, &node, links, &case);
        }
        "send" => {
            let case = arguments.next().unwrap();
            send(
                &shared,
                &case,
                arguments.map(|count| count.parse().unwrap()).collect(),
            );
        }
        _ => panic!("unexpected fixture mode {mode:?}"),
    }
}
