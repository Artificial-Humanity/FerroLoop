//! WebSocket relay and local daemon delivery for a split tree message.
#![cfg(unix)]

use std::io::{BufReader, ErrorKind};
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use fl_core::at::At;
use fl_core::ferrowire::{
    DeliveryReceipt, DeliveryStatus, MessageKind, MessageUrgency, WireAddress, WireMessage,
};
use fl_core::ids::{MessageId, seq_iri};
use fl_core::store::MessageStore;
use fl_store::RedbStore;
use fl_wire::daemon::{
    DaemonConfig, LocalClient, LocalEvent, LocalRequest, LocalResponse, spawn_daemon,
};
use fl_wire::identity::{RouteTable, VendorRoute};
use fl_wire::peer::{PeerFrame, handshake_peer};
use fl_wire::ws::WsStream;

#[used]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
#[cfg_attr(not(target_vendor = "apple"), unsafe(link_section = ".init_array"))]
static INITIALIZE_ISOLATION: extern "C" fn() = {
    extern "C" fn enable() {
        fl_wire::test_isolation::enable();
    }
    enable
};

#[test]
fn tree_receipts_arriving_after_the_message_relay_and_dispatch_once() {
    const TIMEOUT: Duration = Duration::from_secs(5);
    const QUIET: Duration = Duration::from_millis(40);
    let tmp = tempfile::TempDir::new().unwrap();
    let store = Arc::new(RedbStore::open(&tmp.path().join("wire.redb")).unwrap());
    let routes_path = tmp.path().join("routes.json");
    let webhook_path = tmp.path().join("webhook.sock");
    let listener = UnixListener::bind(&webhook_path).unwrap();
    let _fixture = fl_wire::test_isolation::register_unix_socket(&webhook_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let at = At::from_unix_millis(10);
    let mut routes = RouteTable::load(Some(&routes_path));
    routes.upsert_explicit(
        "recipient",
        VendorRoute::Webhook {
            socket_path: webhook_path,
        },
        at.clone(),
    );
    routes.save(Some(&routes_path)).unwrap();
    let psk = b"fixture-only-tree-selector-psk";
    let daemon = spawn_daemon(
        Arc::clone(&store),
        DaemonConfig {
            node_id: "relay".into(),
            host: "relay".into(),
            socket_path: tmp.path().join("relay.sock"),
            routes_path: Some(routes_path),
            home_override: Some(tmp.path().to_path_buf()),
            listen_addr: Some("127.0.0.1:0".into()),
            peers: vec![],
            psk: psk.to_vec(),
        },
    )
    .unwrap();
    let url = format!("ws://{}/wire", daemon.listen_addr().unwrap());
    let connect = |name| {
        let mut ws = WsStream::connect(&url, TIMEOUT).unwrap();
        handshake_peer(&mut ws, name, name, psk, 0, 0, 0).unwrap();
        ws.set_read_timeout(Some(TIMEOUT)).unwrap();
        assert!(matches!(
            ws.recv_json().unwrap(),
            PeerFrame::SyncBatch { .. }
        ));
        ws
    };
    let mut origin = connect("origin");
    let mut observer = connect("observer");
    let local = || LocalClient::connect(daemon.socket_path(), TIMEOUT).unwrap();
    let mut status = local();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let LocalResponse::Status(state) = status
            .request(&LocalRequest::Status {
                include_codex_queues: false,
            })
            .unwrap()
        else {
            panic!("expected daemon status");
        };
        if state.connected_peers.len() == 2 {
            break;
        }
        assert!(Instant::now() < deadline, "peer registration timed out");
        thread::sleep(Duration::from_millis(10));
    }
    let correlation_id = Some(MessageId(seq_iri(500)));
    let mut all = local();
    all.subscribe(None, correlation_id.clone()).unwrap();
    let mut recipient = local();
    recipient
        .subscribe(Some("recipient".into()), correlation_id.clone())
        .unwrap();

    for id in 501..=503 {
        let message = WireMessage {
            id: MessageId(seq_iri(id)),
            thread_id: MessageId(seq_iri(id)),
            reply_to: None,
            correlation_id: correlation_id.clone(),
            sender_id: None,
            sender_name: "sender".into(),
            sender_host: Some("origin".into()),
            to: WireAddress::parse("@tree:root/tester").unwrap(),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "Tree delivery".into(),
            body: "Message first, receipt later.".into(),
            created_at: at.clone(),
            deadline_at: None,
        };
        let publish = PeerFrame::Publish {
            group_offer: false,
            message: message.clone(),
            receipts: vec![],
            direct_delivery_proof: None,
        };
        let first = if id == 501 {
            PeerFrame::SyncBatch {
                registry_events: vec![],
                messages: vec![message.clone()],
                receipts: vec![],
                direct_delivery_proofs: Some(vec![]),
            }
        } else {
            publish.clone()
        };
        origin.send_json(&first).unwrap();
        assert_eq!(observer.recv_json::<PeerFrame>().unwrap(), publish);
        assert!(store.list_wire_receipts(&message.id).unwrap().is_empty());
        assert!(
            matches!(all.wait_for_event(TIMEOUT).unwrap(), Some(LocalEvent::Message { message: got }) if got == message)
        );
        assert!(recipient.wait_for_event(QUIET).unwrap().is_none());

        let receipt = DeliveryReceipt {
            message_id: message.id.clone(),
            recipient_id: seq_iri(505),
            recipient_name: "recipient".into(),
            status: DeliveryStatus::Pending,
            attempts: 0,
            updated_at: at.clone(),
            acked_at: None,
        };
        let later = match id {
            501 => PeerFrame::SyncBatch {
                registry_events: vec![],
                messages: vec![],
                receipts: vec![receipt.clone()],
                direct_delivery_proofs: Some(vec![]),
            },
            502 => PeerFrame::Publish {
                group_offer: false,
                message: message.clone(),
                receipts: vec![receipt.clone()],
                direct_delivery_proof: None,
            },
            _ => PeerFrame::ReceiptUpdate {
                receipt: receipt.clone(),
            },
        };
        origin.send_json(&later).unwrap();
        assert_eq!(
            observer.recv_json::<PeerFrame>().unwrap(),
            PeerFrame::ReceiptUpdate {
                receipt: receipt.clone(),
            }
        );
        assert!(
            matches!(recipient.wait_for_event(TIMEOUT).unwrap(), Some(LocalEvent::Message { message: got }) if got == message)
        );
        assert!(all.wait_for_event(QUIET).unwrap().is_none());

        let deadline = Instant::now() + TIMEOUT;
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "tree webhook delivery timed out");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("{err}"),
            }
        };
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let pushed: WireMessage = serde_json::from_reader(BufReader::new(stream)).unwrap();
        assert_eq!(pushed, message);
        assert!(matches!(
            observer.recv_json::<PeerFrame>().unwrap(),
            PeerFrame::ReceiptUpdate { receipt: got }
                if got.message_id == message.id && got.recipient_id == receipt.recipient_id
                    && got.status == DeliveryStatus::Acked && got.attempts == 1
        ));
        origin.send_json(&later).unwrap();
        assert!(recipient.wait_for_event(QUIET).unwrap().is_none());
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }
}
